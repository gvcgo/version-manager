//! Bindings: `vmrGetResponse` / `vmrGetResponseEx` / `vmrGetProxy` (mirroring Go
//! `lua_global/req.go`, `proxy.go`, plus a status-aware extension).
//!
//! Key semantics (Go quirk): `vmrGetResponse` **returns a userdata-wrapped string**
//! (`StringUD`) for `vmrInitSelection` / `vmrInitGJson` to unwrap; on failure it returns an
//! empty-string userdata. `StringUD` implements `__tostring`, so `tostring(resp)` yields the
//! HTTP body. `vmrGetResponseEx` is the status-aware variant: it returns a plain Lua string
//! body plus the HTTP status code (0 on transport error).
//!
//! The proxy only reads the `VCOLLECTOR_PROXY` env (truthy boolean parsing); it does not go through the reverse-proxy chain.

use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use mlua::{Lua, MetaMethod, Table, UserData, UserDataMethods, Value};

use crate::bindings::register_fn;

pub const PROXY_ENV_NAME: &str = "VCOLLECTOR_PROXY";
const DEFAULT_TIMEOUT: u64 = 180;

/// Default User-Agent for plugin HTTP requests. Many sites reject empty or
/// tool-looking UAs; plugins can still override it through the headers table.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";

/// Return wrapper of vmrGetResponse (the Go userdata holds a string).
///
/// `__tostring` makes `tostring(resp)` return the actual body; it does not turn the
/// value into a Lua string (`type(resp)` remains `"userdata"`).
#[derive(Clone)]
pub struct StringUD(pub String);

impl UserData for StringUD {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |lua, this, ()| {
            lua.create_string(&this.0)
        });
    }
}

fn env_bool(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.to_lowercase().as_str(), "true" | "1" | "t" | "yes" | "on"))
        .unwrap_or(false)
}

fn proxy_from_env() -> Option<String> {
    if env_bool(PROXY_ENV_NAME) {
        std::env::var(PROXY_ENV_NAME).ok()
    } else {
        None
    }
}

/// HTTP response (status 0 = transport/client error).
struct HttpResponse {
    body: String,
    status: u16,
}

/// GET request; never fails: transport errors surface as status 0 with an empty body.
/// `read_error_body` controls whether non-2xx response bodies are consumed; the legacy
/// `vmrGetResponse` leaves them unread, while `vmrGetResponseEx` returns them.
fn http_get(
    url: &str,
    timeout_secs: u64,
    headers: &[(String, String)],
    read_error_body: bool,
) -> HttpResponse {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template("{spinner:.green} {msg}").expect("valid progress template"),
    );
    pb.set_message(format!("fetching {url}"));
    pb.enable_steady_tick(Duration::from_millis(100));

    let result = (|| -> Result<HttpResponse, String> {
        let mut builder = reqwest::blocking::Client::builder().user_agent(DEFAULT_USER_AGENT);
        if let Some(p) = proxy_from_env() {
            if let Ok(proxy) = reqwest::Proxy::all(&p) {
                builder = builder.proxy(proxy);
            }
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        let mut req = client
            .get(url)
            .timeout(Duration::from_secs(timeout_secs.max(1)));
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body = if (200..300).contains(&status) || read_error_body {
            resp.text().map_err(|e| e.to_string())?
        } else {
            String::new()
        };
        Ok(HttpResponse { body, status })
    })();

    pb.finish_and_clear();
    result.unwrap_or(HttpResponse {
        body: String::new(),
        status: 0,
    })
}

/// Parses a proxy URI → (scheme, host, port); empty/invalid returns Go semantics ("","","0").
fn split_proxy_uri(s: &str) -> (String, String, String) {
    let Some((scheme, rest)) = s.split_once("://") else {
        return (String::new(), String::new(), "0".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (scheme.to_string(), h.to_string(), p.to_string())
        }
        _ => (scheme.to_string(), authority.to_string(), String::new()),
    }
}

fn request_timeout(timeout: i64) -> u64 {
    if timeout > 0 {
        timeout as u64
    } else {
        DEFAULT_TIMEOUT
    }
}

fn request_headers(headers_tbl: Option<Table>) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(t) = headers_tbl {
        for (k, v) in t.pairs::<Value, Value>().flatten() {
            headers.push((str_of(&k), str_of(&v)));
        }
    }
    headers
}

pub fn register(lua: &Lua) -> mlua::Result<()> {
    register_fn(
        lua,
        "vmrGetResponse",
        |_, (url, timeout, headers_tbl): (String, i64, Option<Table>)| {
            let timeout = request_timeout(timeout);
            let headers = request_headers(headers_tbl);
            let resp = http_get(&url, timeout, &headers, false);
            // Preserve the legacy contract: non-2xx or empty 2xx bodies become "".
            let body = if (200..300).contains(&resp.status) && !resp.body.is_empty() {
                resp.body
            } else {
                String::new()
            };
            Ok(StringUD(body))
        },
    )?;

    register_fn(
        lua,
        "vmrGetResponseEx",
        |_, (url, timeout, headers_tbl): (String, i64, Option<Table>)| {
            let timeout = request_timeout(timeout);
            let headers = request_headers(headers_tbl);
            let resp = http_get(&url, timeout, &headers, true);
            Ok((resp.body, resp.status as i64))
        },
    )?;

    register_fn(lua, "vmrGetProxy", |_, ()| {
        let cfg = vmr_core::conf::VMRConf::new().proxy_uri;
        let (scheme, host, port) = if cfg.is_empty() {
            (String::new(), String::new(), "0".to_string())
        } else {
            split_proxy_uri(&cfg)
        };
        Ok((scheme, host, port))
    })?;
    Ok(())
}

/// Lua value → string (matching gopher-lua `LValue.String()`).
pub fn lua_string_to_owned(s: &mlua::String) -> String {
    s.to_string_lossy()
}

pub fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => lua_string_to_owned(s),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Nil => String::new(),
        Value::Table(_) => "<table>".to_string(),
        Value::UserData(_) => "<userdata>".to_string(),
        Value::Function(_) => "<function>".to_string(),
        other => format!("{other:?}"),
    }
}

/// Reads a table field (missing → "", mirroring Go GetStringFromLTable).
pub fn table_str(t: &Table, key: &str) -> mlua::Result<String> {
    let v: Value = t.get(key)?;
    Ok(str_of(&v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn str_of_variants() {
        assert_eq!(str_of(&Value::Integer(12)), "12");
        assert_eq!(str_of(&Value::Boolean(true)), "true");
        assert_eq!(str_of(&Value::Nil), "");
    }

    #[test]
    fn proxy_split() {
        assert_eq!(
            split_proxy_uri("http://127.0.0.1:7890"),
            (
                "http".to_string(),
                "127.0.0.1".to_string(),
                "7890".to_string()
            )
        );
        assert_eq!(
            split_proxy_uri(""),
            (String::new(), String::new(), "0".to_string())
        );
        assert_eq!(split_proxy_uri("socks5://h:1080").0, "socks5");
    }

    /// Serves one HTTP response on a loopback port and captures the request headers.
    fn serve(response: &'static [u8], captured: Option<Arc<Mutex<Vec<u8>>>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(c) = captured {
                c.lock().unwrap().extend_from_slice(&request);
            }
            let _ = stream.write_all(response);
        });
        port
    }

    #[test]
    fn string_ud_tostring_returns_body_without_changing_type() {
        let lua = Lua::new();
        let ud = lua.create_userdata(StringUD("hello".into())).unwrap();
        lua.globals().set("resp", ud).unwrap();
        let out: String = lua.load("return tostring(resp)").eval().unwrap();
        assert_eq!(out, "hello");
        let ty: String = lua.load("return type(resp)").eval().unwrap();
        assert_eq!(ty, "userdata");
    }

    #[test]
    fn get_response_keeps_legacy_empty_body_on_error() {
        let lua = crate::bindings::new_runtime().unwrap();
        let port = serve(
            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
            None,
        );
        let body: String = lua
            .load(format!(
                "return tostring(vmrGetResponse('http://127.0.0.1:{port}/', 5, {{}}))"
            ))
            .eval()
            .unwrap();
        assert_eq!(body, "");
    }

    #[test]
    fn response_ex_returns_body_and_status() {
        let lua = crate::bindings::new_runtime().unwrap();

        let ok = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            None,
        );
        let (body, status): (String, i64) = lua
            .load(format!(
                "return vmrGetResponseEx('http://127.0.0.1:{ok}/', 5, {{}})"
            ))
            .eval()
            .unwrap();
        assert_eq!((body.as_str(), status), ("hello", 200));

        let limited = serve(
            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
            None,
        );
        let (body, status): (String, i64) = lua
            .load(format!(
                "return vmrGetResponseEx('http://127.0.0.1:{limited}/', 5, {{}})"
            ))
            .eval()
            .unwrap();
        assert_eq!((body.as_str(), status), ("busy", 429));
    }

    #[test]
    fn response_ex_reports_transport_errors_as_status_zero() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
            // The listener is dropped here: the port refuses connections.
        };
        let lua = crate::bindings::new_runtime().unwrap();
        let (body, status): (String, i64) = lua
            .load(format!(
                "return vmrGetResponseEx('http://127.0.0.1:{port}/', 2, {{}})"
            ))
            .eval()
            .unwrap();
        assert_eq!((body.as_str(), status), ("", 0));
    }

    #[test]
    fn default_user_agent_is_browser_and_can_be_overridden() {
        let lua = crate::bindings::new_runtime().unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let port = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            Some(captured.clone()),
        );
        let _: String = lua
            .load(format!(
                "return (vmrGetResponseEx('http://127.0.0.1:{port}/', 5, {{}}))"
            ))
            .eval()
            .unwrap();
        let request = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
        assert!(
            request.contains(DEFAULT_USER_AGENT),
            "default UA missing: {request}"
        );

        let captured = Arc::new(Mutex::new(Vec::new()));
        let port = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            Some(captured.clone()),
        );
        let _: String = lua
            .load(format!(
                "return (vmrGetResponseEx('http://127.0.0.1:{port}/', 5, {{ ['User-Agent'] = 'custom/1.0' }}))"
            ))
            .eval()
            .unwrap();
        let request = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
        assert!(
            request.contains("custom/1.0"),
            "override UA missing: {request}"
        );
    }
}

//! Shared application operations and data models for the `vmr` CLI and TUI.
//!
//! The CLI, TUI and MCP server all operate on the same plugin metadata, version lists,
//! installed SDKs and install/uninstall requests. Keeping those operations here avoids
//! coupling the TUI to the CLI binary crate.

use std::path::{Path, PathBuf};

use vmr_core::names::{check_name, is_valid_name};
use vmr_core::paths;
use vmr_installer::{common, finder, installer as ins, pixi_env};
use vmr_lua::types::{Item, installer_kind};
use vmr_lua::{Plugin, Plugins};

pub fn find_plugin_for(sdk: &str) -> Option<Plugin> {
    let mut plugins = Plugins::new();
    plugins
        .get_by_plugin_name(sdk)
        .or_else(|| plugins.get_by_sdk_name(sdk))
}

pub struct PluginRow {
    pub plugin_name: String,
    pub plugin_version: String,
    pub sdk_name: String,
    pub homepage: String,
}

/// Plugin metadata used by `vmr plugins`, the TUI and the MCP `vmr_list_plugins` tool.
pub fn plugin_rows(update_all: bool) -> Result<Vec<PluginRow>, String> {
    if update_all {
        vmr_lua::plugins_update::update_plugins()?;
    }
    let mut all = Plugins::new().load_all();
    if all.is_empty() {
        return Err(
            "no plugins found; check your network/proxy and run `vmr plugins -u`".to_string(),
        );
    }
    all.sort_by(|a, b| a.plugin_name.cmp(&b.plugin_name));
    Ok(all
        .into_iter()
        .map(|p| PluginRow {
            plugin_name: p.plugin_name,
            plugin_version: p.plugin_version,
            sdk_name: p.sdk_name,
            homepage: p.homepage,
        })
        .collect())
}

pub struct VersionRow {
    pub version: String,
    pub installer: String,
    pub os: String,
    pub arch: String,
}

/// Available versions for an SDK; shared by `vmr search`, the TUI and MCP.
pub fn search_versions(sdk: &str, pixi: bool, no_cache: bool) -> Result<Vec<VersionRow>, String> {
    if pixi {
        let versions = vmr_pixi::query_versions_cached(sdk, !no_cache)?;
        let (os, arch) = (
            vmr_pixi::platform::os_name(),
            vmr_pixi::platform::arch_name(),
        );
        return Ok(versions
            .into_iter()
            .map(|v| VersionRow {
                version: v,
                installer: "pixi".to_string(),
                os: os.clone(),
                arch: arch.clone(),
            })
            .collect());
    }

    let mut plugin = find_plugin_for(sdk).ok_or_else(|| format!("no plugin found for: {sdk}"))?;
    let versions = plugin.get_sdk_versions_cached(!no_cache)?;
    let mut names: Vec<String> = versions.keys().cloned().collect();
    vmr_utils::semver::sort_versions(&mut names);
    Ok(names
        .into_iter()
        .filter_map(|v| {
            versions.get(&v).map(|item| VersionRow {
                version: v,
                installer: match item.installer.as_str() {
                    "" => installer_kind::UNARCHIVER.to_string(),
                    // The package is installed through the pixi/rattler backend now.
                    installer_kind::CONDA | installer_kind::CONDA_FORGE => "pixi".to_string(),
                    other => other.to_string(),
                },
                os: item.os.clone(),
                arch: item.arch.clone(),
            })
        })
        .collect())
}

/// Installed versions of one SDK.
#[derive(Clone)]
pub struct SdkVersions {
    /// SDK name as used in the version directory.
    pub sdk: String,
    /// Plugin name when a plugin owns the SDK, otherwise the SDK name.
    pub label: String,
    pub versions: Vec<String>,
    pub current: Option<String>,
}

/// Installed versions of one SDK: plugin metadata when available, else the disk layout.
///
/// An invalid name yields an empty result instead of a disk access: callers include `.vmr.lock`
/// entries and MCP arguments, and `sdk_version_dir` would otherwise create a directory outside
/// the versions root.
pub fn sdk_versions(sdk: &str) -> SdkVersions {
    if !is_valid_name(sdk) {
        return SdkVersions {
            sdk: sdk.to_string(),
            label: sdk.to_string(),
            versions: Vec::new(),
            current: None,
        };
    }
    if let Some(plugin) = find_plugin_for(sdk) {
        let info = finder::find_all(&plugin.sdk_name, &plugin.plugin_name);
        return SdkVersions {
            sdk: plugin.sdk_name,
            label: plugin.plugin_name,
            versions: info.installed,
            current: info.current,
        };
    }
    let root = common::sdk_version_dir(sdk);
    SdkVersions {
        sdk: sdk.to_string(),
        label: sdk.to_string(),
        versions: installed_version_names(&root, sdk),
        current: current_with_plugin(&root, sdk, sdk),
    }
}

/// Version root directories (`<sdk>_versions`) that contain at least one installed version.
///
/// Read-only commands such as `local` may create an empty version root as a side effect;
/// those are removed here so they do not show up as "installed SDKs".
pub fn version_roots() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(paths::versions_dir()) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(sdk) = name.strip_suffix(common::VERSION_DIR_SUFFIX) else {
                continue;
            };
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let has_versions = std::fs::read_dir(e.path())
                .map(|it| {
                    it.flatten()
                        .any(|x| x.file_type().map(|t| t.is_dir()).unwrap_or(false))
                })
                .unwrap_or(false);
            if has_versions {
                out.push((sdk.to_string(), e.path()));
            } else {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Installed versions for every SDK that has at least one version on disk.
pub fn installed_versions_all() -> Vec<SdkVersions> {
    let plugins = Plugins::new().load_all();
    version_roots()
        .into_iter()
        .map(|(sdk, root)| {
            if let Some(p) = plugins.iter().find(|p| p.sdk_name == sdk) {
                let info = finder::find_all(&p.sdk_name, &p.plugin_name);
                SdkVersions {
                    sdk: p.sdk_name.clone(),
                    label: p.plugin_name.clone(),
                    versions: info.installed,
                    current: info.current,
                }
            } else {
                SdkVersions {
                    sdk: sdk.clone(),
                    label: sdk.clone(),
                    versions: installed_version_names(&root, &sdk),
                    current: current_with_plugin(&root, &sdk, &sdk),
                }
            }
        })
        .collect()
}

/// Installed version directory names for an SDK, prefix stripped and semver-sorted.
pub fn installed_version_names(root: &Path, plugin_name: &str) -> Vec<String> {
    let prefix = format!("{plugin_name}-");
    let mut versions: Vec<String> = std::fs::read_dir(root)
        .map(|it| {
            it.flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.strip_prefix(&prefix).map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    vmr_utils::semver::sort_versions(&mut versions);
    versions
}

/// Current version of an SDK, using the plugin name for the directory prefix.
pub fn current_with_plugin(root: &Path, sdk: &str, plugin_name: &str) -> Option<String> {
    let target = std::fs::read_link(root.join(sdk)).ok()?;
    let name = target.file_name()?.to_string_lossy().into_owned();
    name.strip_prefix(&format!("{plugin_name}-"))
        .map(str::to_string)
}

/// Outcome of a global install/switch, shared by the CLI and MCP.
pub struct InstallSummary {
    pub sdk_name: String,
    pub plugin_name: String,
    pub version: String,
    pub path: PathBuf,
    pub pixi: bool,
    pub already_installed: bool,
}

pub fn dir_has_entries(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false)
}

/// Resolves `sdk@version` into an install request (shared by CLI, TUI and MCP).
pub fn build_install_request(
    spec: &str,
    session: bool,
    to_lock: bool,
    pixi: bool,
) -> Result<ins::InstallRequest, String> {
    let (sdk, version) = match spec.split_once('@') {
        Some((s, v)) if !s.is_empty() && !v.is_empty() => (s.to_string(), v.to_string()),
        _ => {
            return Err("usage: vmr use <sdk>@<version>".to_string());
        }
    };
    // sdk/version/plugin names become path components under ~/.vmr/versions.
    check_name("sdk name", &sdk)?;
    check_name("version", &version)?;

    let mut plugin = find_plugin_for(&sdk);
    if plugin.is_none() && !pixi {
        return Err(format!("no plugin found for: {sdk}"));
    }

    let version = if version == "latest" {
        plugin
            .as_mut()
            .ok_or_else(|| format!("no plugin found for: {sdk}"))?
            .sorted_versions_result()?
            .into_iter()
            .next()
            .ok_or_else(|| format!("no versions found for {sdk}"))?
    } else {
        version
    };
    // `latest` resolves against remote version metadata, so this is not covered above.
    check_name("version", &version)?;

    let item = if pixi {
        Item {
            os: vmr_pixi::platform::os_name(),
            arch: vmr_pixi::platform::arch_name(),
            installer: installer_kind::CONDA.to_string(),
            ..Default::default()
        }
    } else {
        plugin
            .as_mut()
            .expect("checked above")
            .get_version_result(&version)?
            .ok_or_else(|| format!("version not found: {sdk}@{version}"))?
    };

    // A pixi/conda install always uses the conda prefix layout. Do not reuse the plugin's
    // `InstallerConfig`: it describes the upstream archive (e.g. Go's `GOROOT` layout), not
    // the conda prefix, even when a plugin with the same SDK name exists.
    let ic = if pixi {
        pixi_env::installer_config()
    } else {
        match plugin.as_mut() {
            Some(p) => p.get_installer_config()?,
            None => vmr_lua::types::InstallerConfig::default(),
        }
    };
    let (sdk_name, plugin_name) = match &plugin {
        Some(p) => (p.sdk_name.clone(), p.plugin_name.clone()),
        None => (sdk.clone(), sdk.clone()),
    };
    Ok(ins::InstallRequest {
        sdk_name,
        plugin_name,
        version_name: version,
        version: item,
        ic,
        mode: if session {
            ins::InvokeMode::Sessionly
        } else if to_lock {
            ins::InvokeMode::ToLock
        } else {
            ins::InvokeMode::Globally
        },
    })
}

pub fn summarize(req: &ins::InstallRequest, pixi: bool, already_installed: bool) -> InstallSummary {
    InstallSummary {
        sdk_name: req.sdk_name.clone(),
        plugin_name: req.plugin_name.clone(),
        version: req.version_name.clone(),
        path: req.symbol_path(),
        pixi,
        already_installed,
    }
}

/// Installs and globally activates `sdk@version` without printing (used by MCP).
pub fn install_spec(spec: &str, pixi: bool) -> Result<InstallSummary, String> {
    let req = build_install_request(spec, false, false, pixi)?;
    let already_installed = dir_has_entries(&req.install_dir());
    match ins::install(&req)? {
        ins::Action::Done => Ok(summarize(&req, pixi, already_installed)),
        ins::Action::RunSession => {
            Err("session installs are not supported in this mode".to_string())
        }
    }
}

/// Uninstalls `sdk@version` / `sdk@all`; returns the status message (printing is the
/// caller's job).
pub fn uninstall_spec(spec: &str) -> Result<String, String> {
    let (sdk, version) = match spec.split_once('@') {
        Some((s, v)) if !s.is_empty() && !v.is_empty() => (s.to_string(), v.to_string()),
        _ => {
            return Err("usage: vmr uninstall <sdk>@<version>|all".to_string());
        }
    };
    // `all` schedules a `remove_dir_all` on the version root, so the name decides what is deleted.
    check_name("sdk name", &sdk)?;
    check_name("version", &version)?;

    let mut plugin = find_plugin_for(&sdk);

    if version == "all" {
        let (sdk_name, plugin_name) = match &plugin {
            Some(p) => (p.sdk_name.clone(), p.plugin_name.clone()),
            None => (sdk.clone(), sdk.clone()),
        };
        ins::uninstall_all(&sdk_name, &plugin_name);
        return Ok(format!("all versions of {plugin_name} uninstalled."));
    }

    // A conda-only install has no Lua plugin/version metadata; still remove its directory.
    let item = match plugin.as_mut() {
        Some(p) => p.get_version_result(&version)?.unwrap_or_default(),
        None => Item::default(),
    };
    let (sdk_name, plugin_name) = match &plugin {
        Some(p) => (p.sdk_name.clone(), p.plugin_name.clone()),
        None => (sdk.clone(), sdk.clone()),
    };
    // Unset the entries that `vmr use` actually wrote. A pixi marker means the conda layout,
    // even when a plugin with the same SDK name exists (`vmr use -p go@...`); a no-plugin
    // install has no archive layout to fall back to, so also use the pixi layout.
    let install = common::install_dir(&sdk_name, &plugin_name, &version);
    let ic = match plugin.as_mut() {
        Some(p) if !pixi_env::is_pixi_prefix(&install) => p.get_installer_config()?,
        _ => pixi_env::installer_config(),
    };
    let req = ins::InstallRequest {
        sdk_name,
        plugin_name: plugin_name.clone(),
        version_name: version.clone(),
        version: item,
        ic,
        mode: ins::InvokeMode::Globally,
    };
    ins::uninstall(&req)?;
    Ok(format!("{plugin_name} {version} uninstalled."))
}

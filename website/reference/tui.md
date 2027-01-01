# TUI

`vmr tui` (alias `vmr ui`) opens an interactive lazygit-style terminal interface for browsing plugins, searching available versions, and managing installed SDKs. Actions use the same install, switch, session, lock, and uninstall operations as the CLI.

```sh
vmr tui
# or
vmr ui
```

The TUI requires an interactive terminal: stdin and stdout must both be TTYs. The minimum window size is 60×14; smaller terminals show a resize prompt until the window is enlarged.

## Layout

```text
+----------------------+----------------------------------------+
| Areas                | Content                                |
|   Plugins       120  |  Plugins › go — available versions     |
|   Local SDKs      8  |  VERSION  INSTALLER  OS/ARCH  STATUS   |
|                      |  ...                                   |
| Info                 |                                        |
|   Plugin: go         |                                        |
|   SDK: go            |                                        |
+----------------------+----------------------------------------+
| Progress (only while an operation is running)                  |
+----------------------------------------------------------------+
| Status / confirmation prompt / filter input                    |
| Context hints                                                  |
+----------------------------------------------------------------+
```

- **Areas** (sidebar, top): switches between `Plugins` and `Local SDKs`; the number on the right is the item count.
- **Info** (sidebar, bottom): details of the selected plugin (`Plugin`, `SDK`, `Version`, `Home`) or installed SDK (`SDK`, `Plugin`, `Installed`, `Current`).
- **Content**: the active table (plugins, available versions, local SDKs, or installed versions).
- **Progress**: appears during downloads, installs, uninstalls, and refreshes. It shows a spinner, task label, progress bar, and transferred bytes for up to three active tasks, plus a count of additional active tasks.
- **Footer**: shows the current status message (info in green, errors in red), an uninstall confirmation prompt, or the filter input; the bottom line shows context-sensitive key hints.

On startup the `Plugins` area is selected unless no plugins are available and local SDKs exist. The content pane starts focused.

## Views

| View | Columns | Opened from |
| --- | --- | --- |
| Plugins | `PLUGIN`, `SDK`, `VERSION`, `HOMEPAGE` | `Plugins` area |
| Available versions | `VERSION`, `INSTALLER`, `OS/ARCH`, `STATUS` | `Enter` on a plugin |
| Local SDKs | `SDK`, `PLUGIN`, `VERSIONS`, `CURRENT` | `Local SDKs` area |
| Installed versions | `VERSION`, `STATUS` | `Enter` on a local SDK |

In the available-versions table, `STATUS` marks the active version as `current` (green) and other installed versions as `installed` (yellow). In the installed-versions table, the active version is marked `current` (green).

## Key bindings

Press `?` inside the TUI to open the built-in key-binding help. Close it with `?`, `Esc`, or `q`.

### Navigation

| Key | Action |
| --- | --- |
| `j` / `k`, `Down` / `Up` | Move down/up. In the sidebar this switches areas. |
| `gg` / `G` | Jump to the top/bottom. In the sidebar: `Plugins` / `Local SDKs`. |
| `Ctrl-d` / `Ctrl-f` | Scroll one page down. |
| `Ctrl-u` / `Ctrl-b` | Scroll one page up. |
| `h` / `Left` | Go back: clear the active filter, leave an open detail view, then move focus to the sidebar. |
| `l` / `Right` | Move focus to the content pane. |
| `Tab` / `Shift-Tab` | Switch focus between the sidebar and the content pane. |
| `Enter` | Perform the context action below. On a sidebar-focused pane, move focus to the content pane. |
| `/` | Start filtering the current list. |
| `Esc` | Clear the filter / leave the detail view / return focus to the sidebar. |
| `?` | Open key-binding help. |
| `q` | Quit when idle. |
| `Ctrl-c` | Quit immediately. |

`Ctrl-d`/`Ctrl-u` and `Ctrl-f`/`Ctrl-b` both scroll by the visible page size.

### Actions

| Key | Context | Action |
| --- | --- | --- |
| `Enter` | Plugins list or Local SDKs list (content focused) | Open the available-versions or installed-versions list. |
| `Enter`, `i` | Available versions | Install the selected version and activate it globally. |
| `Enter`, `u` | Installed versions | Activate the selected installed version globally. |
| `s` | Available versions or Installed versions | Install/activate the selected version in a new session shell, then leave the TUI. |
| `L` | Available versions or Installed versions | Write the selected version to the project's `.vmr.lock`, activate it in a new session shell, then leave the TUI. The lock file is created in the current directory or the nearest existing `.vmr.lock` is updated. |
| `d` | Installed versions | Uninstall the selected version. Press `y`/`Y` to confirm; any other key cancels. |
| `c` | Installed versions | Clear cached files for the selected version. |
| `c` | Plugins list | Clear cached files for the selected plugin. |
| `R` | Plugins list | Update plugins and reload the list. |
| `R` | Local SDKs list | Reload installed SDKs from disk. |
| `R` | Available versions | Recrawl the version list, bypassing the cache. |
| `R` | Installed versions | Reload the installed version list. |

Global install/activate actions keep the TUI open, refresh the affected lists, and print the result in the footer. Session and lock actions exit the TUI and launch a child shell with the selected version in its environment.

The `c` cache action only applies in the Plugins list and in an installed-versions view. It is not available from the available-versions view.

## Filtering

Press `/` to filter the current list; focus moves to the content pane and the footer shows the filter input.

- Typing filters rows by a case-insensitive substring.
- `Backspace` deletes the last character.
- `Ctrl-u` clears the filter input.
- `Enter` stops editing and keeps the filter applied.
- `Esc` clears the filter and stops editing.

While a filter is applied, the content title shows `filter="..."`. Pressing `Esc` or `h`/`Left` in normal mode clears the filter before leaving the current view.

Filtered fields by view:

| View | Matched fields |
| --- | --- |
| Plugins | plugin name, SDK, plugin version |
| Available versions | version, installer |
| Local SDKs | SDK, plugin label |
| Installed versions | version |

## Confirmations and busy state

- Uninstalling a version requires confirmation: the footer shows `Uninstall <sdk>@<version>? Press y to confirm, any other key cancels.` While this prompt is active, only `y`/`Y` executes the uninstall; any other key cancels it. `Ctrl-c` still exits immediately.
- Downloads, installs, uninstalls, plugin updates, and version refresh actions run in the background with a progress panel. While one is running, action keys (`Enter`, `i`, `u`, `s`, `L`, `d`, `c`, `R`, `q`) are ignored and the footer reports `operation in progress...`; navigation and help still work. `Ctrl-c` remains available to exit.
- While a filter is being edited, printable keys are inserted into the filter instead of triggering shortcuts.

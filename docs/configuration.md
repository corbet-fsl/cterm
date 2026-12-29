# Configuration

cterm uses TOML configuration files stored in platform-specific locations:

- **Linux**: `~/.config/cterm/`
- **macOS**: `~/Library/Application Support/com.cterm.terminal/`
- **Windows**: `%APPDATA%\cterm\`

## Main Configuration (`config.toml`)

The main configuration file controls general behavior, appearance, and keyboard shortcuts.

### General Settings

```toml
[general]
# Shell to use (defaults to $SHELL or /bin/sh)
default_shell = "/bin/bash"

# Arguments to pass to the shell
shell_args = []

# Initial working directory (optional)
working_directory = "/home/user/projects"

# New tabs/splits start in the active pane's foreground directory (GTK;
# Cocoa/Win32 keep their current behavior). Set false to always use
# working_directory above instead.
tab_inherit_cwd = true
split_inherit_cwd = true

# Number of lines to keep in scrollback buffer
scrollback_lines = 10000

# What happens to a window's shells when the window closes:
#   "keep" (default) - detach and keep every shell running in ctermd;
#                      the next start brings them back with tabs, splits, and titles
#   "end"            - end the window's shells on close
# Works the same on Linux (GTK), macOS (Cocoa), and Windows (Win32).
# Also configurable in Preferences → General.
on_window_close = "keep"

# Ask for confirmation when closing with running processes
confirm_close_with_running = true

# Environment variables to set
[general.env]
EDITOR = "vim"
TERM = "xterm-256color"
```

### Appearance Settings

```toml
[appearance]
# Theme name (built-in or custom)
theme = "Tokyo Night"

# Cursor style: "block", "underline", or "bar"
cursor_style = "block"

# Whether the cursor should blink
cursor_blink = true

# Background image (absolute path recommended, empty = none). Painted
# under default cell backgrounds; explicit cell colors still cover it.
# GTK-only for now.
# background_image = "/home/user/wallpaper.png"
# Background image opacity (0.0 - 1.0) and fit: cover, contain, stretch, tile.
# background_image_opacity = 1.0
# background_image_fit = "cover"

[appearance.font]
# Font family (monospace font recommended)
family = "JetBrains Mono"

# Font size in points
size = 12
```

### Tab Settings

```toml
[tabs]
# When to show the tab bar: "always", "multiple", or "never"
show_tab_bar = "always"

# Tab bar position: "top" or "bottom"
tab_bar_position = "top"
```

### Desktop Notification Filtering

```toml
[notifications]
# Operator allow/deny lists over the Kitty OSC 99 `f=` (application name)
# and `t=` (notification types) identity. All lists default to empty, which
# allows everything (today's behavior). Deny wins over allow; a non-empty
# allow-list requires a positive match (exact, case-sensitive). Untagged
# notifications (e.g. legacy OSC 9/777) never match deny entries but also
# never satisfy an allow-list. `filter_rules` adds Kitty-grammar deny rules
# (`field:regexp` over title/body/app/type with and/or/not/parens/quotes,
# or `all`); invalid rules are logged and ignored. Enforced on GTK before
# delivery.
# allow_apps = ["myapp"]
# deny_apps = ["spammy"]
# allow_types = ["email"]
# deny_types = ["marketing"]
# filter_rules = ["app:spammy or body:\"(?i)promo\""]
# Notify when a shell command finishes (needs OSC 133 markers from the
# shell): off by default; only commands running at least this long, and
# only while the window is hidden by default.
# command_finished = false
# command_finished_min_secs = 5
# command_finished_only_unfocused = true
```

### Keyboard Shortcuts

```toml
[shortcuts]
# Tab management
new_tab = "Ctrl+Shift+T"
close_tab = "Ctrl+Shift+W"
next_tab = "Ctrl+Tab"
prev_tab = "Ctrl+Shift+Tab"

# Pane management
# "horizontal" divides the width into left/right panes; "vertical" divides
# the height into top/bottom panes.
split_pane_horizontal = "Ctrl+Shift+Backslash"
split_pane_vertical = "Ctrl+Shift+Minus"
close_pane = "Ctrl+Shift+Delete"
toggle_pane_zoom = "Ctrl+Shift+Enter"
# Mirror every key to all panes of the active tab (tmux
# `synchronize-panes` semantics). GTK-only for now; Cocoa/Win32 follow.
# Applies to keys, not pastes.
broadcast_input = "Ctrl+Shift+Y"

# Pane focus and divider movement
focus_pane_left = "Ctrl+Alt+Left"
focus_pane_right = "Ctrl+Alt+Right"
focus_pane_up = "Ctrl+Alt+Up"
focus_pane_down = "Ctrl+Alt+Down"
resize_pane_left = "Ctrl+Alt+Shift+Left"
resize_pane_right = "Ctrl+Alt+Shift+Right"
resize_pane_up = "Ctrl+Alt+Shift+Up"
resize_pane_down = "Ctrl+Alt+Shift+Down"

# Clipboard
copy = "Ctrl+Shift+C"
paste = "Ctrl+Shift+V"

# Zoom
zoom_in = "Ctrl+plus"
zoom_out = "Ctrl+minus"
zoom_reset = "Ctrl+0"

# Navigation
scroll_up = "Shift+Page_Up"
scroll_down = "Shift+Page_Down"
prompt_previous = "Ctrl+Shift+Z"
prompt_next = "Ctrl+Shift+X"

# Find
find = "Ctrl+Shift+F"
find_next = "F3"
find_previous = "Shift+F3"

# Keyboard hints (GTK only for now)
hints_open = "Ctrl+Shift+H"
hints_copy = "Ctrl+Shift+J"
hints_paste = "Ctrl+Shift+K"
```

#### Keyboard hints

A hint shortcut puts letter labels on the URLs and file paths shown in the
focused pane (including a scrolled-back view). Type a label to choose one:

- `hints_open` opens it, `hints_copy` copies it, `hints_paste` types it into
  the terminal. Holding Shift while typing a label copies it and holding Ctrl
  while typing a label pastes it, in any mode.
- Escape, any key that does not continue a label, a click, scrolling or losing
  focus leaves the mode. Backspace takes back a typed letter. Keys typed while
  the labels are up are never sent to the program.
- A pasted hint has its control characters removed and is bracketed when the
  program asked for bracketed paste, so it does not submit anything by itself.

Matched are `http://`, `https://`, `file://` and `www.` addresses and paths
beginning with `/` or `~/`. Relative paths are not matched. Lines that the
terminal wrapped itself are read as one; text that a full-screen program broke
into rows on its own is not.

Text on screen is untrusted, so opening is limited:

- Only `http`, `https` and local `file` addresses and paths that exist on the
  machine cterm runs on are opened (a path printed by a remote session is
  looked up locally). The target goes to the desktop opener as one argument,
  never through a shell. A trailing `:line:column` is ignored.
- A file is handed to the opener only if it is not executable and has a known
  document, image, media or source extension. For anything else, such as
  scripts, programs, `.desktop` files or HTML, its folder is opened instead.

## Sticky Tabs (`sticky_tabs.toml`)

Sticky tabs are persistent tab configurations that appear in the File menu and can be quickly opened. They're ideal for frequently-used commands or AI coding assistants.

```toml
[[tabs]]
# Display name in the menu
name = "Claude"

# Command to run
command = "claude"

# Optional: Arguments to pass
args = []

# Optional: Tab color (hex color code)
color = "#7c3aed"

# Optional: Keep tab open after command exits
keep_open = true

# Optional: Working directory
cwd = "/home/user/projects"

[[tabs]]
name = "Claude (Continue)"
command = "claude"
args = ["-c"]
color = "#7c3aed"
keep_open = true

[[tabs]]
name = "Python REPL"
command = "python3"
color = "#3572A5"
keep_open = false
```

## Custom Themes (`themes/`)

Custom themes are TOML files placed in the `themes/` subdirectory of the configuration folder.

Example theme file (`themes/my-theme.toml`):

```toml
name = "My Custom Theme"

[colors]
# Standard colors (0-7)
black = "#000000"
red = "#ff0000"
green = "#00ff00"
yellow = "#ffff00"
blue = "#0000ff"
magenta = "#ff00ff"
cyan = "#00ffff"
white = "#ffffff"

# Bright colors (8-15)
bright_black = "#808080"
bright_red = "#ff8080"
bright_green = "#80ff80"
bright_yellow = "#ffff80"
bright_blue = "#8080ff"
bright_magenta = "#ff80ff"
bright_cyan = "#80ffff"
bright_white = "#ffffff"

# Special colors
background = "#1a1b26"
foreground = "#c0caf5"
cursor = "#c0caf5"
selection_background = "#33467c"
selection_foreground = "#c0caf5"
```

## Built-in Themes

cterm includes several built-in themes:

- **Default Dark** - A simple dark theme
- **Default Light** - A simple light theme
- **Tokyo Night** - Popular dark theme with purple accents
- **Dracula** - Classic dark theme with vibrant colors
- **Nord** - Arctic, north-bluish color palette

Select themes through the menu: **View → Theme → [Theme Name]**

## Keyboard Shortcut Format

Shortcuts are specified as a combination of modifiers and a key:

**Modifiers:**
- `Ctrl` - Control key
- `Shift` - Shift key
- `Alt` - Alt/Option key
- `Super` - Super/Windows/Command key

**Keys:**
- Letters: `A` through `Z`
- Numbers: `0` through `9`
- Function keys: `F1` through `F12`
- Special keys: `Tab`, `Enter`, `Escape`, `Space`, `Backspace`, `Delete`, `Insert`, `Home`, `End`, `PageUp`, `PageDown`, and the arrow names
- Symbols: `Plus`, `Minus`, `Equals`, `Backslash`, `BracketLeft`, `BracketRight`, and their literal characters

**Examples:**
```toml
new_tab = "Ctrl+Shift+T"
zoom_in = "Ctrl+plus"
find = "Ctrl+Shift+F"
focus_pane_left = "Ctrl+Alt+Left"
```

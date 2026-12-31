---
title: Themes
description: Make a Chasm colour theme, adapt a terminal palette, and preview changes as you edit.
---

## Make a theme

Run `chasm config path` to find your config file. Create a `themes/` directory beside it and save this example as `themes/harbour.yaml`. The usual path is `~/.config/chasm/themes/harbour.yaml`.

```yaml
name: Harbour Night
background: "#172331"
foreground: "#dce6ee"
accent: "#80bfff"
red: "#ff8787"
green: "#94d5a5"
yellow: "#efd180"
purple: "#caabff"
cyan: "#70d6d3"
```

Run `chasm config check`. In the command palette, open **Select theme…**. Your own themes come first, under **Yours**. Highlight **Harbour Night** to preview it, then press Enter to save it as `ui.theme` or Esc to cancel. Once you select it, edit the file and save to see the colours change.

## Choose a theme

Open **Select theme…** in the command palette. Type part of a name to narrow the list, and press Tab to see only dark or only light themes. The app takes on the highlighted theme's colours until you press Enter to keep it or Esc to go back.

In **Settings → Appearance**, choose **One theme**, or **Follow system** to set a **Light theme** and a **Dark theme** that change with the OS.

**Next theme** and **Previous theme** in the command palette cycle through the same list and save the theme you stop on.

In `config.yaml`, use the filename without its extension, matching the case exactly. Set `ui.theme` to `harbour` to use Harbour Night all the time. This example uses it only when the OS is in dark mode.

```yaml
ui:
  theme: system
  light_theme: catppuccin-latte
  dark_theme: harbour
```

### Built-in names

Chasm comes with 101 themes. Each takes its colours from the original theme for editors.

- **Dark** — `default` (Default Dark), `0x96f`, `abyss`, `andromeda`, `apprentice`, `aura`, `ayu-dark`, `ayu-mirage`, `carbonfox`, `catppuccin-frappe`, `catppuccin-macchiato`, `catppuccin-mocha`, `cobalt2`, `cyberdream`, `doom-one`, `dracula`, `duskfox`, `everforest-dark`, `flexoki-dark`, `github-dark`, `github-dark-dimmed`, `github-dark-high-contrast`, `gruvbox-dark`, `gruvbox-material-dark`, `halcyon`, `horizon`, `houston`, `iceberg-dark`, `kanagawa`, `kanagawa-dragon`, `kimbie-dark`, `material-darker`, `material-ocean`, `material-palenight`, `melange-dark`, `monokai`, `moonfly`, `moonlight`, `night-owl`, `nightfly`, `nightfox`, `noctis`, `nord`, `nordic`, `oceanic-next`, `one-dark`, `one-half-dark`, `oxocarbon`, `railscasts`, `rose-pine`, `rose-pine-moon`, `selenized-dark`, `seti`, `shades-of-purple`, `snazzy`, `solarized-dark`, `sonokai`, `spacegray`, `srcery`, `synthwave-84`, `tender`, `terafox`, `tokyo-night`, `tokyo-night-moon`, `tokyo-night-storm`, `tomorrow-night`, `tomorrow-night-blue`, `tomorrow-night-eighties`, `vague`, `vesper`, `vitesse-dark`, `vs-code-dark`, `xcode-dark`, `zenbones-dark`.
- **Light** — `alabaster`, `ayu-light`, `catppuccin-latte`, `dawnfox`, `dayfox`, `everforest-light`, `flexoki-light`, `github-light`, `gruvbox-light`, `gruvbox-material-light`, `iceberg-light`, `kanagawa-lotus`, `light-owl`, `melange-light`, `noctis-lux`, `one-half-light`, `one-light`, `quiet-light`, `rose-pine-dawn`, `selenized-light`, `solarized-light`, `tokyo-night-day`, `tomorrow`, `vitesse-light`, `vs-code-light`, `xcode-light`, `zenbones-light`.

## Theme file format

Use one UTF-8 YAML file per theme, up to 256 KiB. Chasm reads up to 200 files directly in `themes/` with the extension `.yaml` or `.yml`. It ignores filenames starting with a dot.

Start the filename with an ASCII letter or digit. The rest of the name before the extension can also contain hyphens and underscores. Names must be unique even if you ignore case and the extension. The [built-in names](#built-in-names), `system` and `null` are reserved in any case.

Write colours as `"#rrggbb"`, `"#rgb"` or `"rrggbb"`. Keep the quotes around values starting with `#` because YAML treats an unquoted `#` as a comment.

### App colours

All eight colours in the example are required, and they're enough for a complete theme. Chasm uses `background` and `foreground` for the main surface and text, and mixes the two for borders, hover and selection backgrounds, and shades of text. The other six colours supply accents, status indicators, syntax highlighting and the terminal palette.

Eight base colours can't specify exact syntax mappings like strings or function names. To match another theme closely, also set its [code colours](#code-colours) and any of the optional UI keys below.

When adapting another terminal theme, copy its background, foreground, red, green, yellow and cyan. Try its blue for `accent` and magenta for `purple`. Chasm has no importer for other theme formats.

| Optional key | Purpose | Default |
| --- | --- | --- |
| `name` | Display name, 1 to 60 characters after trimming spaces and free of control characters | Filename without the extension |
| `panel` | Sidebar and other panels | A shade derived from the app colours |
| `raised` | Menus, popovers and your prompts | A shade derived from the app colours |
| `hover` | Hovered row | A shade derived from the app colours |
| `selected` | Selected row | A shade derived from the app colours |
| `border` | Lines between surfaces | A shade derived from the app colours |
| `muted` | Secondary text | A shade derived from the app colours |
| `orange` | Orange accent | Equal parts red and yellow |
| `question` | Indicator for a question waiting for your answer | Equal parts accent and purple |

### Code colours

Add any of these keys under `syntax` to colour code blocks and diffs.

```yaml
syntax:
  keyword: "#caabff"
  string: "#94d5a5"
  function: "#80bfff"
  parameter: "#efd180"
  comment: "#7d90a3"
```

| Key | Colours | Default |
| --- | --- | --- |
| `keyword` | `if`, `for`, `await` | Purple |
| `import` | `use`, `import`, `export` | `keyword` |
| `return` | `return` | `keyword` |
| `declaration` | `let`, `pub`, `struct` | `keyword` |
| `function_keyword` | `fn`, `def`, `function` | `declaration` |
| `operator` | `+`, `=>` | A shade of the foreground |
| `punctuation` | Brackets, commas, semicolons | Muted text |
| `tag_punctuation` | The angle brackets of tags | `punctuation` |
| `string` | Strings | Green |
| `escape` | `\n`, and placeholders such as `{}` | Cyan |
| `regexp` | Regular expressions | `escape` |
| `number` | Numbers | Orange |
| `constant` | Names in capitals, such as `MAX_SIZE` | `number` |
| `boolean` | `true`, `null` | `constant` |
| `type` | Types and classes | Yellow |
| `builtin_type` | The language's own types, such as `u32` | `type` |
| `function` | Functions and links | Accent |
| `builtin_function` | Built-in functions | `function` |
| `macro` | Macros | `builtin_function` |
| `identifier` | Other names, such as local variables | Foreground |
| `variable` | Variables with a sigil, such as `$HOME` | Foreground |
| `builtin_variable` | `self`, `this` | Red |
| `parameter` | Parameters and command options | Foreground |
| `property` | Fields and members | Foreground |
| `key` | JSON, YAML and TOML keys, CSS properties | `property` if you set it, otherwise accent |
| `tag` | HTML and JSX tags | Red |
| `attribute` | HTML attributes | Orange |
| `annotation` | Annotations and decorators | `attribute` |
| `comment` | Comments | A shade of the foreground |
| `heading` | Markdown headings | Accent |
| `list_marker` | Markdown list markers | Cyan |
| `inserted`, `deleted`, `changed` | Lines in a `diff` code block | Green, red, yellow |
| `diff_range` | A diff's `@@` lines | Purple |
| `invalid` | Syntax errors | Red |

### Terminal colours

With the default `terminal.theme: app` in `config.yaml`, you can add any of the following keys under `terminal` in the **theme file**. If you set [`terminal.theme` to `ghostty`](/configuration/#terminal), Ghostty colours take precedence.

```yaml
terminal:
  background: "#111c29"
  foreground: "#dce6ee"
  cursor: "#efd180"
  selection: "#324b66"
  black: "#263746"
  red: "#ff8787"
  green: "#94d5a5"
  yellow: "#efd180"
  blue: "#80bfff"
  magenta: "#caabff"
  cyan: "#70d6d3"
  white: "#c5d1db"
  bright_black: "#748699"
  bright_red: "#ffa3a3"
  bright_green: "#adebbd"
  bright_yellow: "#ffe39b"
  bright_blue: "#a1d2ff"
  bright_magenta: "#dec4ff"
  bright_cyan: "#96eeeb"
  bright_white: "#f5faff"
```

The terminal inherits the app background and foreground. The cursor defaults to the terminal foreground and the selection to 30% app accent mixed with 70% terminal background.

The keys from `black` through `bright_white` are ANSI colours 0–15 in order. **Chasm uses each ANSI colour you supply exactly as written.** It derives missing slots independently from the app colours and terminal background and foreground. For example, setting `terminal.blue` alone leaves `bright_blue` based on the app accent.

## Contrast

Chasm classifies a theme as dark if the background is darker than the foreground, and light if it's lighter. The two must have a contrast ratio of at least 1.5:1. The same minimum and light/dark direction apply to an explicit `panel`, `raised`, `hover` or `selected` against `foreground` and an explicit `terminal.background` against `terminal.foreground` (or `foreground` if omitted).

Chasm can lighten text and accents in dark themes or darken them in light themes for readability. This includes code colours, which it moves less than text, the terminal foreground and cursor, and the hues used to generate ANSI colours. It leaves the specified backgrounds and terminal selection colour unchanged.

## Errors and deletion

Chasm watches the directory for new files and edits. Check **Diagnostics** or run `chasm config check` for the filename and, when available, the line number. Unknown keys produce warnings. A missing required colour, invalid value or insufficient background contrast prevents the file from loading.

If you make a mistake while editing, Chasm keeps the last version it loaded successfully until you fix the file. A new theme with errors stays out of the picker.

If you delete the file, Chasm reports the setting that refers to it and uses that setting's default. For `ui.theme` and `ui.dark_theme` that's Default Dark. For `ui.light_theme` it's Catppuccin Latte. Restore the file under the same name to use it again.

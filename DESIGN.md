# Personal Downloader — Design System

**Native and calm.** Solid surfaces, crisp contrast, one blue accent. Feels like a macOS System Settings pane.
Implementation: [`src/styles.css`](src/styles.css). Screens: [`src/index.html`](src/index.html).

## Principles
1. **Solid, not glassy.** Content sits on solid cards. Only the toolbar is frosted, because content scrolls under it.
2. **One colour.** Blue = primary button, progress, focus, links, the selected quality. Green/red only for done/failed.
3. **Farsi is first-class content.** The UI is English, but every user-facing string from the outside world (titles, uploaders, links, errors, paths) has `dir="auto"`, so Farsi reads right-to-left and right-aligns inside its own box. Rows never mirror: thumbnail left, actions right.
4. **Quiet until needed.** Row actions appear on hover/focus; options collapse into one line; the strip only shows while something is happening.
5. **Native feel.** System UI font, light/dark, reduced motion and reduced transparency respected, no network fonts.

## Typography
| Role | Size / weight |
|---|---|
| Body, tabs, buttons | 13 / 400–600 |
| Link field | 15 / 400 |
| Row title | 14 / 500, one line + ellipsis (picker: 15 / 600, two lines) |
| Meta, captions | 12 / 400, secondary colour, `·` separators |
| Group label (Video / Audio) | 11 / 600, uppercase, 0.04em tracking |

Font stack: `Vazirmatn` (bundled, variable, `unicode-range` limited to Arabic script) → system UI font
(SF Pro / Segoe UI Variable / system-ui). Every Farsi glyph gets Vazirmatn and every Latin glyph the system font, even within one title.
Dates are English and relative (Today, Yesterday, Oct 23). Changing numbers use tabular figures. Sentence case everywhere.

## Colour tokens
| Token | Light | Dark | Use |
|---|---|---|---|
| `--bg` | `#f5f5f7` | `#161618` | Window |
| `--surface` | white | `#222225` | Cards |
| `--line` | ink 8% | white 8% | Card rims, separators |
| `--fill` | grey 12% | grey 24% | Tabs track, buttons, inputs, progress track |
| `--label` / `--label-2` | `#1d1d1f` / 62% | `#f5f5f7` / 60% | Text |
| `--accent` | `#0a66e8` | `#3b8bff` | Actions, progress, focus |
| `--success` / `--danger` | `#1f8a3c` / `#d70015` | `#4ade80` / `#ff6b61` | Saved / failed |

## Pages
Three tabs in a segmented control centred in the 52px toolbar (macOS traffic lights overlay its left side).

```
          [ Download | Library 37% | Settings ]
 ┌───────────────────────────────────────────────┐
 │ Paste a link                        [ Find download ] │  pasting a URL fetches at once
 └───────────────────────────────────────────────┘
 ┌───────────────────────────────────────────────┐
 │ ↓ Title                      1 of 2 · 37%   › │  strip → Library; "Saved · Show in Finder" 6 s after
 └───────────────────────────────────────────────┘
 after Find download, the picker card appears below:
 ┌───────────────────────────────────────────────┐
 │ ▭▭▭  Title (2 lines) · uploader · 1:02:05   ✕ │
 │ VIDEO  ◉ Best  1080p60 · vp9          310 MB │  one row per height
 │        ○ 720p  mp4 · h264             120 MB │
 │ AUDIO  ○ MP3 / ○ Original                     │
 │ ▸ All formats (6)                             │
 ├───────────────────────────────────────────────┤
 │ Options ⌃ Metadata · Subtitles   [Download 310 MB] │  sticky to the window bottom
 └───────────────────────────────────────────────┘
```
- **Library:** compact toolbar with search and saved count, followed immediately by active downloads and a dense file table. Quality, format, size and downloader are visible badges beside each saved file. No introductory heading, stats strip or expandable file details. Hovering a filename exposes its full path in the tooltip. Actual aria2c progress carries an engine badge; fallback returns it to yt-dlp. Open, reveal and remove actions remain visible.
- **Settings:** compact Downloads / Connection / Tools / About switcher directly below the main navigation, with icons and a clear selected state, plus a dedicated aria2c tab for saved connection, split, bandwidth, timeout, retry and torrent-peer settings. No page header or repeated section titles. Dense preference rows and a compact tools table; tool descriptions are available on hover. A stable root scrollbar gutter prevents width changes between short and scrollable pages. All tools, including yt-dlp, share a dense table with pictograms, repository links, a Why needed column with hover/focus explanations, numeric versions (full builds in tooltips), and “-” for missing versions. Tools use a table with one installed version and Download/Update action per tool, plus Download/update all; optional tools can be installed before first use. Grouped rows, label left, control right.
  yt-dlp shows its version; a system install (pip, Homebrew) gets **Use built-in yt-dlp**, which downloads the standalone build
  the app updates itself. About shows the app version, **Check for updates**, then **Restart to update** once a delta is downloaded.
- **Download:** one centered URL/magnet input, a visible list of supported input categories, an automatic tool selector and an Open .torrent file action. No Recent section. Local torrent files are copied into the app cache (20 MiB limit), then parsed by aria2c before file selection. Larger preview and guided quality selection after fetching. Thumbnails load lazily through a bounded backend HTTP request using the selected proxy, with an in-memory cache and a fallback icon.
- **Supported sources:** one searchable directory merges site capabilities across tools. Category filters cover video/audio, images, live streams and files/torrents. Each row shows source type and tool badges. Only the results list scrolls; the dialog locks background scrolling. Gallery/live documentation links remain in the footer.
- **Activity log:** fixed-height rolling preview moves new lines upward, fading and slightly blurring older lines at the top. Show all expands a selectable scroll box that follows output only while the reader is at the bottom. Retains the latest 2,000 lines per link; output remains available after fetching completes.
- Options remember the last choice, including subtitle languages, which are pre-selected when a video has them.
- The last quality is remembered. Unfinished downloads return paused on the next launch; queued ones can be moved up. Clear history and Cancel all need a second click.
- A link or .torrent file can be dropped on the window. Fetching has a Cancel button; errors offer Try again and Copy.
- **Menu bar / tray panel:** 340×420, borderless; Download and Library tabs, then Open app and Quit. It asks for quality each time unless one is fixed under Advanced, and hides when it loses focus. The icon is the drop and arc alone, in one colour.
- **Following** lists watched channels and playlists on the Download page; a copied link is offered there too.
- The Library tab shows the active percent, or a red dot when something failed. An OS notification fires on finish/fail when the window isn't focused.

## Controls
| Control | Size | Look |
|---|---|---|
| Card | radius 12 | Surface + 1px rim |
| Primary key | 36 tall, radius 8 | Accent fill, white 600; spinner while fetching |
| Button | 28 tall, radius 7 | Fill, 500 |
| Icon button | 28 square, radius 7 | Secondary colour, fill on hover |
| Tabs | 26 tall in a 30 track | Selected = surface + small shadow |
| Quality row | radius 8 | Radio · quality · details · size; selected gets accent 12% |
| Chip | 26 tall | Fill; accent when on |
| Progress | 4 tall | Fill track, accent bar; strip uses a 2px bottom line |

## Motion
Picker and options panel rise in (6px, 250ms). Press scales to .96. Progress width transitions 400ms linear.
Empty submit shakes the link field. `prefers-reduced-motion` turns everything off.

## Copy
- Labels are verbs: Fetch, Download, Change, Check now, Show in Finder (Show in folder elsewhere), Try again.
- Errors say what happened and what's possible. Status is a sentence: "yt-dlp 2026.10.10 is up to date".
- No "simply", "just", "easily".

## Accessibility
- Tabs are `role=tab` with `aria-selected`; icon buttons have `aria-label` + tooltip; focus ring is 2px accent.
- Row actions stay visible while the row has focus; history rows are focusable and open on Enter.
- ⌘V / Ctrl+V outside a text field pastes into the link field. Done/failed are words plus colour.

# WristRig Theme & Skin Authoring Guide (Flexbox v3.2)

This guide explains how to create custom themes for **WristRig** using the declarative Flexbox layout engine (`taffy` + Direct2D / `tiny-skia`).

---

## 1. Directory Layout & Hot Reload

```text
themes/
└── my-theme/
    ├── theme.json       # Required manifest (`skin.json` also supported)
    └── icons/           # Optional theme-owned icon pack (`keyboard.png`, `desktop.png`, ...)
        └── keyboard.png
```

Activate your theme in `wristrig.json` (`"active": "my-theme"`) or select it directly from the **Settings → Theme** dropdown in VR. With `"hot_reload": true`, saving `theme.json` reloads the VR overlay within ~1 second.

---

## 2. Top-Level `skin.json` Schema (v3)

```json
{
  "schema_version": 3,
  "id": "my-skin",
  "name": "My Skin",
  "version": "1.0.0",
  "anchor": "top",
  "animation": {
    "transition_ms": 180,
    "hover_ms": 110,
    "window_open": "scale_fade",
    "window_open_ms": 200,
    "window_open_scale": 0.88,
    "window_close": "reverse",
    "state_transition": "slide",
    "state_transitions": { "settings": "zoom_in" },
    "state_out_ms": 90,
    "modal_open": "pop",
    "swipe_transition": "slide_fade",
    "swipe_distance_px": 110.0,
    "swipe_rubber_band": true
  },
  "icon_style": "soft",
  "icon_color": "accent",
  "icons": {
    "keyboard": "icons/keyboard.png"
  },
  "swipe": {
    "order": ["compact", "expanded", "settings"],
    "up": "open_window:tablet",
    "down": "close_window:tablet",
    "wrap": true,
    "threshold_px": 56.0
  },
  "canvas": { "width": 760, "height": 560, "transparent": true },
  "style": {
    "corner_radius": 24.0,
    "button_radius": 18.0,
    "glass_sheen": true,
    "toggle_style": "pill",
    "bg_color": "#7c84966e",
    "surface_color": "#747c8e62",
    "border_color": "#ffffff55",
    "button_bg": "#ffffff22",
    "button_hover_bg": "#ffffff48",
    "text_color": "#fffffff8",
    "muted_color": "#eef2f8c8",
    "success_color": "#30d158ff",
    "danger_color": "#ff453aff"
  },
  "default_state": "compact",
  "default_theme": "blue",
  "themes": {
    "blue": { "label": "Blue", "accent": "#0a84ffff" }
  },
  "root": { ... },
  "states": {
    "compact": { ... },
    "expanded": { ... },
    "settings": { ... }
  }
}
```

### Size Standard

People switch themes freely and set the panel anywhere from 8 cm to 30 cm wide on the wrist. A theme is judged **at the smallest size**: its text must still be readable and its buttons still easy to press. Because the panel width is the user's setting, what matters is how large things are **relative to the canvas width**:

| | Minimum | On a 600 px wide canvas | At 8 cm |
|---|---|---|---|
| Smallest text (`size`, button `font_size`) | 2.5% of the canvas width | 15 px | 2 mm |
| Text people must read to use the panel (time, button labels) | 3% | 18 px | 2.4 mm |
| Button height and width | 10% | 60 px | 8 mm |
| Gap between two buttons | 1.5% | 9 px | 1.2 mm |

Decorative text that carries no information may be smaller. A wide canvas does not give more room: a 760 px canvas shown 8 cm wide needs 19 px text for the same result, so put what does not fit into a floating window (`windows`) instead of shrinking it. Floating windows are sized in metres of their own (`width_meters`), so inside them keep to the sizes the bundled themes use: 18 px text and 48 px buttons on a 780 px canvas at 0.5 m.

### Background Opacity (user setting)
The user's **Background Opacity** setting (Settings → Display) thins the panel *background* only:
- The `card` fill, border and shadow of every `row` / `col` follow it. Add `"solid": true` to a card that must stay as drawn.
- An embed can hide its outer card with `{"type":"widget_embed","widget_id":"clock","card":false}` or follow Background Opacity with `"solid":false`. These affect the empty placeholder or the embedded app's root row/col card. Omitting both preserves the app's card style and the solid empty placeholder. Inner cards keep their own settings.
- An `image` follows it only when it has `"backdrop": true` (a wallpaper under the content). Other pictures are content and stay solid.
- Text, icons, rings, buttons and everything else are never thinned by the setting. To make a button or tile see-through, give it a translucent colour in the theme (`#RRGGBBAA`).
- The setting multiplies the theme's own alpha, so a glass theme stays glass and gets lighter from there. `0%` removes the background entirely.

### Colours, Light and Lettering

- `"blend": "add"` on text, lines, arcs, images and row/col cards adds premultiplied RGB **and alpha**, saturating each at 1. A single light on clear pixels keeps its own opacity. Overlaps brighten inside the panel texture. A card's children choose their own blend. Example: `{"type":"line","color":"accent/40","blend":"add"}`. CPU fallback uses normal compositing.
- **Colour presets**: `"colors":{"ice":{"label":"Ice","accent":"#56cdff","palette":{"text":"#e4f9ff","ink_edge":"#089abe"}}}`. Next colour switches all entries. Palette keys are `bg`, `surface`, `accent`, `border`, `button_bg`, `button_hover_bg`, `text`, `muted`, `success`, `danger`, or a custom name. Values are hex colours with optional opacity. Use a name like `"color":"ink_edge/60"`. Window palette entries take precedence over preset entries, which take precedence over style defaults. Unknown names use the text colour.
- **Opacity on any colour**: add `/<percent>` to a colour name or hex: `"accent/30"`, `"#ffffff/8"`. Works wherever a colour is accepted.
- **Text without a card behind it**: `outline` draws a line around the letters (`outline_width`, default 1.5 px), `shadow` a shifted copy behind them (`shadow_offset`, default `[0, size/14]`), `glow` a soft light spreading out (`glow_radius`, default a third of the size). They can be combined; each takes a colour, usually with an opacity (`"glow": "accent"`, `"shadow": "#000000/60"`).
- **Stroke caps and blur**: `{"type":"arc","sweep":225,"thickness":10,"cap":"round","glow":"accent","glow_radius":18}`. Lines and arcs accept `"butt"` (default) or `"round"`. GPU glow extends past the box, up to 96 px (default three stroke widths or one third of the text size). Zero disables it. CPU fallback omits halos and decorative strokes.
- **Glowing strokes**: `line` and `arc` take `glow` too. Layer several with `"accent/40"`-style colours for brighter cores.
- **Text is measured as it is drawn.** Earlier versions measured text about a quarter narrower than Direct2D drew it, so themes had to give every text a `w`. That is no longer needed; text without `w` takes its real width, and `align: "center"` / `"right"` land where expected.
- **Private fonts**: declare `"fonts":{"display":"fonts/Display.ttf"}` at the top level and set `"font":"display"` on a text node or button label. Use theme-relative paths (TTF or OTF, first face). Absolute paths, parent segments and links outside the folder are rejected. An unavailable face uses `ui`. The built-in names `ui` and `mono` are reserved.
- **Letter spacing**: `{"type":"text","text":"SIGNAL","font":"display","letter_spacing":-1.5}`. Positive or negative pixels between letters affect both layout and drawing (default 0).
- **Weight, slant and case**: `"weight": 700` (100 to 900), `"italic": true` and `"case": "upper"` (or `"lower"`) on a text node. They work with the built-in `ui` and `mono` fonts too. A face that lacks the weight or slant is thickened or slanted by the renderer, which is cruder than a real bold.
- **Font adjustments**: a font can be declared with details instead of just its file: `"fonts":{"display":{"file":"fonts/Display[wght].ttf","weight":700,"shift_y":-0.06}}`. `weight` picks the weight of a variable font (declare the file twice under two names for two weights). `shift_y` moves the text down (positive) or up as a fraction of its size, for faces that sit higher or lower in their line than the built-in ones, so nodes need no per-font `y` corrections.
- **Button labels**: `text_color` sets the label colour, `text_align: "center"` centres it on any shape (rectangular buttons keep it left by default).
- **Clock parts**: `{time.hh}` and `{time.mm}` (also `ss`, `h12`, `ampm`) for stacked or split layouts.

### Pictures
- `tint` paints the picture's shape in a colour and keeps only its transparency, so one white pattern follows every theme colour (`"tint": "accent/60"`). `radius` rounds the corners (half the box for a circle); it is ignored when `tint` is set.
- `image.src` is a PNG or JPEG inside the theme folder. Large photos are shrunk to 1280 px on the long side when loaded.
- `fit`: `"stretch"` (default, fills the box and distorts), `"cover"` (fills the box and crops, keeps proportions) or `"contain"` (whole picture inside the box).
- **Picture folder**: when `src` names a folder (e.g. `"src": "photos"`), one `.png` / `.jpg` / `.jpeg` from it is shown, picked at random, and it cross-fades to another every `interval_secs` seconds (default `60`; `0` keeps the first pick). Users add their own pictures by dropping files into that folder; it is read again at every change. An empty or missing folder draws nothing.

### Date Text
- `{time.date}` shows the date in the format the user picked in Settings → Display → Date Format (`en` `WED DEC 09`, `dmy` `WED 09 DEC`, `ja` `12月9日(水)`, `ja_short` `12/9(水)`, `iso` `2026-12-09`; "auto" follows the language). Leave room: the formats differ in width.
- A theme whose look depends on one format sets `"date_format"` at the top level of `theme.json` to one of those ids or to a `strftime` pattern (`"%d.%m.%Y"`; English names, upper-cased). `{time.date}` then uses it, unless the user turns **Theme Date Style** off.
- `{time.date_user}` is always the user's format.

### Anchor, Animations, Icons & 4-Way Swipe
- **`anchor`**: `"top"` (default — keeps the top edge fixed when height changes), `"bottom"`, or `"center"`.
- **`animation`**:
  - `transition_ms` / `hover_ms`: Screen transition and button hover glow durations (`0` for instant).
  - `state_transition`: effect played when a button switches the screen (`set_state`). Default `"fade"`.

    | Effect | What it does |
    |---|---|
    | `none` | Swaps at once |
    | `fade` | Fades in |
    | `slide` | Slides in from the right when going to a later screen, from the left when going back (order from `swipe.order`; without it, returning to `default_state` counts as back) |
    | `slide_left` / `slide_right` / `slide_up` / `slide_down` | Slides in, moving in that direction |
    | `zoom_in` / `zoom_out` | Grows from slightly smaller / shrinks from slightly larger |
    | `pop` | Grows past full size and settles |
    | `drop` | Falls in from above and bounces |
    | `flip_x` / `flip_y` | Opens from a thin line, like a card turning |
    | `wipe_left` / `wipe_right` / `wipe_up` / `wipe_down` | Uncovers the screen in that direction |
    | `curtain` | Opens from the middle to both sides |
    | `reveal` | Opens from the centre outwards |
    | `flicker` | Flashes unevenly, then steady (old tube / terminal) |
    | `cascade` | The children of the screen's root `row` / `col` rise in one after another |

    Travel distance of the slide effects is `swipe_distance_px`. Effects that scale or clip
    (`zoom_*`, `pop`, `flip_*`, `wipe_*`, `curtain`, `reveal`) need the GPU renderer; the CPU
    fallback shows a fade instead.
  - `state_transitions`: effect per target screen, e.g. `{ "settings": "zoom_in", "home": "slide_right" }`.
  - `state_out_ms`: time the old screen takes to leave (the same effect backwards) before the new one appears. Default `0`: only the new screen animates.
  - `easing`: `"out"`, `"linear"`, `"in"`, `"in_out"`, `"back"` (overshoot), `"bounce"`, `"elastic"`. Unset uses each effect's own curve (`pop` → `back`, `drop` → `bounce`, others → `out`).
  - `modal_open`: effect for in-panel modals, same names as `state_transition` (default `"fade"`).
  - `window_open`: `"none"`, `"fade"` (default), `"scale_fade"`, `"pop"`, `"zoom_out"`, `"slide_up"`, `"slide_down"`, `"slide_left"`, `"slide_right"`, or `"drop"` (+ `window_open_ms`, `window_open_scale`).
  - `window_close`: `"none"`, `"fade"` (default), or `"reverse"` (the open animation backwards) (+ `window_close_ms`, default `140`).
  - `swipe_transition`: `"none"`, `"fade"` (default), `"slide"`, or `"slide_fade"` (+ `swipe_distance_px`, `swipe_rubber_band`).
- **`icons` / `icon_style` / `icon_color`**:
  - Override any app/icon ID with a theme-relative PNG path (`"icons/obs.png"`) or custom text glyph, or simply drop `themes/<id>/icons/<app_id>.png`.
  - `icon_style`: `"none"`, `"soft"`, `"squircle"`, or `"circle"` badge container behind icons.
- **`swipe`**: 4-way gesture config (`order` for left/right cycling, plus explicit `left`, `right`, `up`, `down` state names or commands, `wrap`, `threshold_px`).
- **`style.glass_sheen`**: `true` enables subtle spatial glass sheen; `false` renders flat colors.
- **`style.toggle_style`**: `"pill"` (sliding white knob) or `"badge"` (`ON`/`OFF` text pill).

---

## 3. Flexbox Nodes (`root` & `states.<name>`)

Layout is automatic by default: no manual `x, y` coordinates are needed. Any node accepts `w`, `h`, `flex`, and **`visible_if`** (`"widget.flag"` or `"!widget.flag"` — hidden nodes collapse automatically).

### Free Placement (`x`, `y`)

Any node except `spacer` may also carry **`x`** and/or **`y`** (canvas pixels). Such a node leaves its parent's Flexbox flow and is pinned at that offset from the parent's top-left corner (the parent's `padding` does not shift it).

```json
{ "type": "col", "w": 440, "h": 260, "card": "bg", "children": [
  { "type": "text",   "x": 28, "y": 22,  "text": "{time.hhmm}", "size": 64 },
  { "type": "button", "x": 28, "y": 188, "w": 180, "h": 46, "label": "Apps", "on_click": "set_state:apps" }
] }
```

- Siblings are drawn in declaration order, so a later sibling overlaps (and receives clicks before) an earlier one.
- A container whose children are all free-placed has no content size of its own: give it an explicit `w` / `h`.
- Give free-placed parts an explicit `w` / `h`. A leaf part without `w` falls back to 160 px wide (text and badges size to their content).
- Free and automatic children can be mixed in one container; the automatic ones are laid out as if the free ones were absent.
- Free placement costs nothing extra at runtime: it is resolved in the same single layout pass, only on redraw.
- Requires WristRig 0.1.7 or later (set `"min_wristrig_version": "0.1.7"`); older builds ignore `x` / `y`.

| Node `type` | Key Properties |
|---|---|
| `row` / `col` | `gap`, `padding`, `align` (`start`/`center`/`end`/`stretch`), `justify` (`start`/`center`/`end`/`between`/`around`), `card`, `border`, `radius`, `chamfer`, `shadow`, `solid`, `blend`, `children` |
| `state_switch` | Renders `states.<active_state>` with theme-configured fade/slide transition |
| `spacer` | `flex` (default `1`) |
| `text` | `text` (`{widget.key}` templates), `size`, `blend`, `font` (`"ui"`/`"mono"`/theme alias), `letter_spacing`, `weight`, `italic`, `case`, `color`, `align` (`"left"`/`"center"`/`"right"`; give it a `w` wider than the text to see the alignment), `outline` + `outline_width`, `glow` + `glow_radius`, `shadow` + `shadow_offset` |
| `bar` | `value_key` (`0..100`), `color` |
| `ring` | `value_key` (`0..100`), `thickness`, `color`, `track_color`, `label` |
| `button` | `label`, `sublabel`, `badge`, `status_key`, `shape` (`"rect"`/`"pill"`/`"circle"`), `borderless`, `active_state`, `font`, `font_size`, `text_color`, `text_align` (`"center"`/`"left"`), `on_click` |
| `badge` | Compact Web-style status pill: `text`, `color`, `dot` (`true` for glowing live dot) |
| `divider` | Hairline separator: `orientation` (`"horizontal"`/`"vertical"`), `label`, `color` |
| `line` | Straight line across its box: `dir` (`"h"` default / `"v"` / `"down"` / `"up"`), `color`, `thickness`, `cap`, `glow`, `glow_radius`, `blend` |
| `arc` | Part of a circle fitted in its box: `start` (degrees clockwise from the top), `sweep` (default 360), `color`, `thickness`, `cap`, `glow`, `glow_radius`, `blend` |
| `switch` | Sliding toggle switch: `label`, `value_key`, `on_click` |
| `tabs` | Segmented tab bar: `items` (`[{ label, state, on_click }]`), `style` (`"pill"`/`"underline"`) |
| `slider` | Interactive drag/click slider: `value_key`, `min`, `max`, `label`, `color`, `on_change` (supports `{value}`) |
| `dropdown` | Standalone popup selector: `label`, `value_key`, `options` (or `items_key`), `on_select` (supports `{value}`, `{index}`) |
| `icon` / `image` | `name`, `size`, `color` / `src` (theme-relative PNG or JPEG, or a folder of them), `opacity`, `backdrop`, `fit`, `interval_secs`, `tint`, `radius`, `blend` |
| `home_board` | Customizable drag-and-drop home screen grid (`columns`, `rows`, `gap`, `padding`, `header_height`, `title_size`, `edit_button_w/h`, `show_edit_button`) |
| `favorites_bar` | Pinned app dock (`max_items`, `shape`, `gap`, `empty_text`) |
| `widget_embed` | Inline app widget (`widget_id`, `variant`, `empty_text`, `card`, `solid`) |
| `widget_grid` | Auto-populated app launcher (`columns`, `rows`, `gap`, `padding`, `card_height`, `font_size`, `title`) |
| `settings_panel` | Unified Settings with dropdowns and numeric sliders (`tab_position`, `layout`, `tab_style`, `row_height`, `tab_bg`, `tab_active_bg`, `row_bg`). Its tabs are fixed (`DISPLAY`, `ALERTS`, `APPS`, `CATALOG`, `SYSTEM`); an app's own settings open from its row in `APPS` |
| `list` | Clickable/scrollable list (`items_key`, `title`, `row_height`, `font_size`, `padding`, `on_item_click`, `after_click_state`) |

Numeric settings show the value and minus/plus buttons. Where the row has room
for a slider, clicking or dragging the track previews the value and applies it on release.

---

## 4. Floating Windows (`windows`) & In-Panel Modals (`modals`)

- **Window palette**: `"windows":{"tools":{"root":{"type":"col"},"palette":{"surface":"#172034","accent":"#89dfff"}}}`. Unspecified tokens inherit the active face palette. Use `"floating_frame":{"palette":{"text":"#f0e8dc"}}` for auto-generated app windows.
- **`floating_frame`**: Theme-controlled frame styling for all floating apps (`card`, `border`, `radius`, `padding`, `gap`, `title_size`, `close_button_w`, `close_button_h`, `close_button_shape`, `lock_label`, `close_label`, `shadow`, `default_width_meters`, `default_distance_meters`, `default_curvature`).
- **`windows.<id>`**: `{ "width_meters": 0.64, "distance_meters": 0.74, "curvature": 0.06, "canvas": { ... }, "swipe": { ... }, "state_sizes": { ... }, "root": { ... }, "states": { ... } }`
  - `state_sizes`: Optional per-state physical & canvas size overrides (e.g., wide TKL vs compact Flick keyboard).
  - Commands: `"open_window:<id>"`, `"close_window:<id>"`, `"toggle_window:<id>"`, `"window_curve:<id>"`, `"window_lock:<id>"`.
  - Every unlocked floating window supports **bottom-right corner drag resizing** (`0.20m`–`1.80m`) and **grip grab positioning**.
- **`modals.<id>`**: In-panel modal subtree (`"open_modal:<id>"`, `"close_modal"`, `"toggle_modal:<id>"`).

---

## 5. Data Binding Keys & Commands

- **Keys**: `time.hhmm`, `time.seconds`, `time.hh`, `time.mm`, `time.ss`, `time.h12`, `time.ampm`, `time.date`, `time.date_user`, `vr.elapsed`, `vr.hmd_battery`, `vr.hmd_battery_num`, `vr.left_battery`, `vr.right_battery`, `_win.<id>.curve_label`, `_win.<id>.curved`, `_win.<id>.locked`, `notifications.items`, `<app_id>.<key>`.
- **`on_click` commands**: `"set_state:<state>"`, `"cycle_theme"`, `"open_window:<id>"`, `"close_window:<id>"`, `"toggle_window:<id>"`, `"window_curve:<id>"`, `"window_lock:<id>"`, `"open_modal:<id>"`, `"close_modal"`, `"toggle_modal:<id>"`, `"action:<id>"`, `"widget:<id>:<target>[:<event>]"`, `"flick:<id>:<target>"`, `"sys:select_theme:<id>"`, `"sys:select_language:<lang>"`, `"sys:toggle_widget:<id>"`, `"sys:toggle_hand"`, `"sys:toggle_preset"`, `"sys:wrist_nudge:<x|y|z|roll|width|opacity>:<delta>"`.

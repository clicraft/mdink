# Font Slot Strategy — Feature Specification & Integration Plan

> **Depends on:** Phase 2 complete (syntax highlighting operational)
> **Integrates with:** Phase 5 (JSON theming system)
> **Standards:** All code must follow [standards.md](standards.md)
> **New dependencies:** None (uses existing ratatui `Modifier` flags)

**Goal:** Map every markdown semantic element to one of the four ANSI text attribute
combinations (normal, bold, italic, bold+italic) so that users with per-slot terminal
font configurations get rich typographic hierarchy automatically — with zero extra
config on the mdink side.

---

## Background

Modern terminals (Alacritty, WezTerm, Kitty, Ghostty) allow assigning independent font
families to each of the four ANSI text attribute combinations:

```toml
# Example Alacritty config
[font]
  [font.normal]
    family = "JetBrains Mono"
  [font.bold]
    family = "Iosevka"
  [font.italic]
    family = "Victor Mono"
  [font.bold_italic]
    family = "Fira Code"
```

When a terminal application emits bold (`\e[1m`), italic (`\e[3m`), or bold+italic
(`\e[1;3m`) ANSI codes, the terminal switches to the corresponding font family.
mdink does not need to know which fonts are configured — it only needs to emit the
right modifier combination. Ratatui's `Style` system maps directly to these attributes
via `Modifier` flags.

> **Note on repeated families:** The four slots are fully independent. The same font
> family can appear in multiple slots (e.g. Victor Mono for both italic and bold_italic).

### Cost to users without font slot configuration

**None.** On a terminal where all four slots use the same font family (the default for
most users), the visual result is identical to any other markdown renderer — bold text
is bold, italic text is italic. The font slot strategy is purely additive.

---

## The Four Slots as a Design Vocabulary

| ANSI slot     | Modifier flags                    | Typical terminal font               |
|---------------|-----------------------------------|--------------------------------------|
| Normal        | none                              | Body / coding font (JetBrains Mono)  |
| Bold          | `Modifier::BOLD`                  | Display / heading font (Iosevka)     |
| Italic        | `Modifier::ITALIC`                | Cursive / emphasis font (Victor Mono)|
| Bold + Italic | `Modifier::BOLD \| Modifier::ITALIC` | Alt coding font (Fira Code)      |

---

## Element-to-Slot Mapping

| Markdown element        | Slot            | Rationale                                                |
|-------------------------|-----------------|----------------------------------------------------------|
| Body paragraphs         | **normal**      | Default reading font, maximum legibility                 |
| `**strong**`            | **bold**        | Semantically correct; triggers display font              |
| Headings h1–h3          | **bold**        | Distinguished from body via color + padding              |
| Headings h4–h6          | **bold+italic** | Subordinate headings get a third visual texture          |
| `*emphasis*`            | **italic**      | Semantically correct; triggers cursive font              |
| Block quotes            | **italic**      | Quoted voice reads as "someone else speaking"            |
| Inline code `` `code` ``| **bold+italic** | Best coding font applied to inline code within prose     |
| Code block body         | **normal**      | syntect handles per-token color; base font stays normal  |
| Code block comments     | **italic**      | Renders in cursive automatically (Operator Mono pattern) |
| Table headers           | **bold**        | Distinguished from data rows without requiring color     |
| Link text               | **italic**      | Conventional visual cue for hyperlinks                   |
| `~~strikethrough~~`     | **normal** + `CROSSED_OUT` | No font slot needed                         |
| Footnote labels         | **bold**        | Small and distinct; shares bold slot (no collision risk) |

---

## Slot Conflicts & Resolution

### Conflict 1: Bold — headings h1–h3 vs. `**strong**`

Bold is shared between headings and strong text. If a user reads bold words inside a
heading, both receive identical styling.

| Option | Description | Default? |
|--------|-------------|----------|
| **A — Color carries distinction** | Headings receive distinct `fg` colors. Font texture shared, color differentiates. | **Yes** |
| **B — Reserve bold for headings** | Render `**strong**` as bold+italic. Frees bold slot for headings exclusively. | Opt-in via theme flag |
| **C — Document as limitation** | Note in README that full separation requires graphics protocol support. | Fallback |

Option A is the default. Option B is exposed as `strong_uses_bold_italic: bool` in
the theme's `DocumentStyle`.

### Conflict 2: Bold+italic — h4–h6 vs. inline code vs. footnote labels

The original mapping assigned bold+italic to h4–h6 headings, inline code, *and*
footnote labels. Inline code inside a heading (e.g. `### The \`Config\` struct`)
would be indistinguishable.

**Resolution:** Move footnote labels to the **bold** slot. Footnote labels never
appear inside headings, so they safely share with h1–h3 and strong. This leaves
bold+italic for the h4–h6 / inline code pairing, where color carries distinction.

---

## Implementation Plan

### Stage 1 — Immediate (pre-Phase 5, no new dependencies)

These changes apply the font slot mapping to the existing hardcoded styles. They
can be implemented right now against the current Phase 2 codebase.

#### 1.1 — `src/parser.rs`: Update modifier assignments

**Current state:** All headings h1–h6 use `Modifier::BOLD`. Inline code uses only
`bg` + `fg` colors with no modifiers. Links and block quotes have no styling.

**Changes:**

| Element | Current style | New style |
|---------|--------------|-----------|
| Heading h1–h3 | `Color + BOLD` | No change (already correct) |
| Heading h4–h6 | `Color::White + BOLD` | `Color::White + BOLD \| ITALIC` |
| Inline code | `bg(236) + fg(252)` — no modifiers | `bg(236) + fg(252) + BOLD \| ITALIC` |
| Link text | No style (passthrough) | `ITALIC` pushed onto style stack |
| Block quotes | Currently skipped | `ITALIC` (when Phase 3 implements block quotes) |

**File changes:**

```
fn default_heading_style(level: u8) -> Style
```

Split h4–h6 from h1–h3:

```rust
fn default_heading_style(level: u8) -> Style {
    let color = match level {
        1 => Color::LightCyan,
        2 => Color::Green,
        3 => Color::Yellow,
        _ => Color::White,
    };
    let mut style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    if level >= 4 {
        style = style.add_modifier(Modifier::ITALIC);
    }
    style
}
```

Update `default_code_style()`:

```rust
fn default_code_style() -> Style {
    Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(252))
        .add_modifier(Modifier::BOLD | Modifier::ITALIC)
}
```

Add link styling (push `ITALIC` when entering a link tag):

```rust
// In the match event block:
Event::Start(Tag::Link { .. }) => {
    style_stack.push(Style::default().add_modifier(Modifier::ITALIC));
}
Event::End(TagEnd::Link) => {
    style_stack.pop();
}
```

#### 1.2 — `src/highlight.rs`: Comment scope detection via color heuristic

This is the highest-value single change. After converting a syntect token to a
`Span`, inspect the token's foreground color and force `Modifier::ITALIC` for
comment tokens. This makes code block comments render in the cursive italic font
automatically — matching the convention popularized by Operator Mono and Victor
Mono configurations.

**Why color matching, not scope names?**

`HighlightLines::highlight_line` returns `Vec<(syntect::highlighting::Style, &str)>`
tuples. `syntect::highlighting::Style` contains only `foreground`, `background`, and
`font_style` — there is no scope name. Accessing human-readable scope strings like
`"comment.line.rust"` requires `ScopeRangeIterator` or a parallel `ScopeStack`,
adding significant complexity for a cosmetic feature. The color-matching heuristic
is simpler and reliable across all syntect themes.

**Changes to `syntect_style_to_span`:**

Add an `is_comment: bool` parameter:

```rust
fn syntect_style_to_span(text: &str, style: SyntectStyle, is_comment: bool) -> Span<'static> {
    // ... existing fg/bg/modifier logic ...

    // Force comment tokens into the italic slot so they render in the
    // cursive font on terminals configured with per-slot font families.
    if is_comment {
        modifier |= Modifier::ITALIC;
    }

    Span::styled(
        text.to_string(),
        Style::default().fg(fg).bg(bg).add_modifier(modifier),
    )
}
```

**Changes to `highlight_code`:**

Resolve the comment color once per code block from the active syntect theme,
then pass `is_comment` to each span:

```rust
pub fn highlight_code(
    &self,
    code: &str,
    language: &str,
    theme_name: &str,
) -> Vec<Line<'static>> {
    // ... existing syntax/theme resolution ...

    let comment_color = resolve_comment_color(theme);

    for line in LinesWithEndings::from(code) {
        let Ok(ranges) = highlighter.highlight_line(line, &self.syntax_set) else {
            result.push(Line::from(Span::raw(line.trim_end_matches('\n').to_string())));
            continue;
        };

        let spans: Vec<Span<'static>> = ranges
            .iter()
            .map(|(style, text)| {
                let trimmed = text.trim_end_matches('\n');
                let is_comment = Some(style.foreground) == comment_color;
                syntect_style_to_span(trimmed, *style, is_comment)
            })
            .filter(|span| !span.content.is_empty())
            .collect();

        result.push(Line::from(spans));
    }
    result
}
```

**New helper function:**

```rust
/// Extracts the foreground color used for `comment` scopes in the given
/// syntect theme. Returns `None` if the theme has no explicit comment rule.
///
/// This is resolved once per code block and compared against each token's
/// foreground to detect comments without requiring scope name access.
fn resolve_comment_color(theme: &syntect::highlighting::Theme) -> Option<syntect::highlighting::Color> {
    use syntect::parsing::{Scope, ScopeStack};

    let scope = Scope::new("comment").ok()?;
    let stack = ScopeStack::from_vec(vec![scope]);
    let style = theme.apply_style(
        syntect::highlighting::Style::default(),
        &stack,
    );
    // Only return if the theme actually defines a distinct comment color
    // (i.e. it differs from the theme's default foreground).
    if style.foreground != theme.settings.foreground.unwrap_or_default() {
        Some(style.foreground)
    } else {
        None
    }
}
```

#### 1.3 — Test updates

**parser.rs tests:**

- `test_parser_heading_h4_has_bold_italic`: Verify h4+ headings carry both BOLD and ITALIC.
- `test_parser_inline_code_has_bold_italic`: Verify inline code carries BOLD | ITALIC.
- `test_parser_link_has_italic`: Verify link text carries ITALIC.
- Update `test_parser_heading_styles_are_distinct` to check modifier differences.

**highlight.rs tests:**

- `test_highlight_comment_tokens_are_italic`: Highlight Rust code containing `// comment`,
  verify that the comment span has `Modifier::ITALIC`.
- `test_highlight_non_comment_tokens_not_forced_italic`: Verify that keyword/string tokens
  do NOT have ITALIC forced (unless syntect's theme says so).
- `test_resolve_comment_color_returns_some`: Verify that `resolve_comment_color` returns
  `Some(...)` for the default `base16-ocean.dark` theme.

---

### Stage 2 — Phase 5 Integration (with theming system)

When the JSON theming system is implemented, the font slot mapping becomes
theme-configurable. These changes extend the Phase 5 plan.

#### 2.1 — `src/theme/mod.rs`: Add `strong_uses_bold_italic` flag

Add to `DocumentStyle`:

```rust
#[derive(Deserialize, Clone)]
pub struct DocumentStyle {
    pub margin_left: u16,
    pub margin_right: u16,
    pub bg: Option<String>,
    /// If true, renders **strong** as bold+italic to free the bold slot
    /// exclusively for headings. Default: false.
    #[serde(default)]
    pub strong_uses_bold_italic: bool,
}
```

Add doc comment to `MarkdownTheme` documenting the four-slot vocabulary:

```rust
/// ## Font slot vocabulary
///
/// mdink maps markdown elements to four ANSI attribute combinations.
/// On terminals configured with per-slot font families (Alacritty, WezTerm,
/// Kitty, Ghostty), each slot triggers a different typeface automatically.
///
/// | Slot        | Modifier flags    | Default use                |
/// |-------------|-------------------|----------------------------|
/// | Normal      | none              | Body text, code block base |
/// | Bold        | BOLD              | Headings h1–h3, strong     |
/// | Italic      | ITALIC            | Emphasis, quotes, links    |
/// | Bold+Italic | BOLD + ITALIC     | Headings h4–h6, inline code|
///
/// Theme JSON assigns fg/bg colors per element independently. Color carries
/// visual distinction *within* a slot (e.g. h1 vs h2 both use Bold but
/// have different fg colors).
```

#### 2.2 — Theme-driven modifier resolution

Replace hardcoded `default_heading_style()` and `default_code_style()` with
theme lookups. The `HeadingStyle` struct already has `bold` and `italic` fields —
the font slot mapping becomes the **default values** in the built-in theme JSONs:

```json
// dark.json heading array (positions 0–5 → h1–h6)
"heading": [
  { "fg": "#00ffff", "bold": true,  "italic": false, "underline": false, "prefix": "# ",  "margin_top": 2, "margin_bottom": 1 },
  { "fg": "#00ff00", "bold": true,  "italic": false, "underline": false, "prefix": "## ", "margin_top": 1, "margin_bottom": 1 },
  { "fg": "#ffff00", "bold": true,  "italic": false, "underline": false, "prefix": "### ","margin_top": 1, "margin_bottom": 1 },
  { "fg": null,      "bold": true,  "italic": true,  "underline": false, "prefix": null,  "margin_top": 1, "margin_bottom": 0 },
  { "fg": null,      "bold": true,  "italic": true,  "underline": false, "prefix": null,  "margin_top": 1, "margin_bottom": 0 },
  { "fg": null,      "bold": true,  "italic": true,  "underline": false, "prefix": null,  "margin_top": 1, "margin_bottom": 0 }
]
```

```json
// dark.json inline code
"code_inline": {
  "fg": "#bcbcbc",
  "bg": "#303030",
  "bold": true,
  "italic": true,
  "underline": false,
  "strikethrough": false
}
```

The `heading_style()` and `inline_style()` theme helper functions already read these
boolean flags and convert them to `Modifier` combinations — no special-casing needed.

#### 2.3 — `strong_uses_bold_italic` wiring

In `parser.rs` (post-Phase 5 refactor), the `Event::Start(Tag::Strong)` handler reads
from the theme:

```rust
Event::Start(Tag::Strong) => {
    let mut style = inline_style(&theme.strong);
    if theme.document.strong_uses_bold_italic {
        style = style.add_modifier(Modifier::BOLD | Modifier::ITALIC);
    }
    style_stack.push(style);
}
```

#### 2.4 — Theme JSON defaults

All three built-in themes set `strong_uses_bold_italic: false` (Option A).

```json
"document": {
  "margin_left": 0,
  "margin_right": 0,
  "bg": null,
  "strong_uses_bold_italic": false
}
```

#### 2.5 — Phase 5 tests additions

- Verify `strong_uses_bold_italic: true` produces `BOLD | ITALIC` for strong text.
- Verify `strong_uses_bold_italic: false` (default) produces only `BOLD`.
- Verify theme heading[3..6] have both `bold: true` and `italic: true` in built-in JSONs.
- Verify theme `code_inline` has both `bold: true` and `italic: true` in built-in JSONs.

---

## File Change Summary

### Stage 1 (immediate — no new dependencies)

| File | Change |
|------|--------|
| `src/parser.rs` | Add `ITALIC` to h4–h6 in `default_heading_style()`. Add `BOLD \| ITALIC` to `default_code_style()`. Push `ITALIC` for link start/end events. |
| `src/highlight.rs` | Add `is_comment: bool` param to `syntect_style_to_span()`. Add `resolve_comment_color()` helper. Update `highlight_code()` call site. |

### Stage 2 (with Phase 5 theming)

| File | Change |
|------|--------|
| `src/theme/mod.rs` | Add `strong_uses_bold_italic: bool` to `DocumentStyle`. Add font slot vocabulary doc comment. |
| `src/theme/dark.json` | Set heading[3–5] to `bold+italic`. Set `code_inline` to `bold+italic`. Set `strong_uses_bold_italic: false`. |
| `src/theme/light.json` | Same as dark.json for slot mapping. |
| `src/theme/dracula.json` | Same as dark.json for slot mapping. |

---

## Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Comment color heuristic false positives | Non-comment tokens forced italic | Compare against theme default foreground; only match if distinct |
| syntect theme has no explicit comment color rule | `resolve_comment_color` returns `None` | Return `None` → no tokens are forced italic (safe degradation) |
| Bold+italic inline code conflicts with h4–h6 in headings | `### The \`Config\` struct` visually uniform | Color carries distinction (heading has fg color, code has bg color) |
| `Scope::new("comment")` fails on some syntect versions | `resolve_comment_color` panics | Uses `.ok()?` to return `None` gracefully |

---

## Definition of Done

### Stage 1
- [ ] h4–h6 headings emit `BOLD | ITALIC`
- [ ] Inline code emits `BOLD | ITALIC` (in addition to bg/fg)
- [ ] Link text emits `ITALIC`
- [ ] Code block comments render with `ITALIC` via color heuristic
- [ ] Non-comment code tokens are not affected
- [ ] `cargo test` passes with new and updated tests
- [ ] `cargo clippy -- -D warnings` clean
- [ ] All Phase 1–2 features still work (no regressions)

### Stage 2
- [ ] `strong_uses_bold_italic` flag in `DocumentStyle`
- [ ] Built-in theme JSONs follow the element-to-slot mapping table
- [ ] Font slot vocabulary documented in `MarkdownTheme` doc comment
- [ ] Theme-driven modifier resolution replaces all hardcoded modifiers
- [ ] `cargo test` passes with Stage 2 theme tests

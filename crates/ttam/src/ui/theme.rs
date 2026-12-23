//! The colours: palettes, roles and what a page shares of them.

use ratatui::style::{Color, Modifier, Style};
use ttam_core::model::Provider;

/// The color palette, chosen once at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Palette {
    /// Truecolor roles for a dark background.
    Dark,
    /// The same roles, darkened for a light background.
    Light,
    /// The terminal's own 16 colors, and one fixed color of its 256 where a
    /// provider needs a hue they lack.
    Ansi,
    /// `NO_COLOR`: bold, dim, italic and reverse only.
    Mono,
}

impl Palette {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Ansi => "ansi",
            Self::Mono => "no color",
        }
    }
}

/// Text roles. Greys run from `Bright` to `Rule`. The rest carry meaning
/// (state, severity, provider) or mark a kind of value (model, output, CPU).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    /// Names, counts, the clock.
    Bright,
    /// Values: tokens, CPU %, event labels.
    Text,
    /// Projects and memory.
    Soft,
    /// Secondary values: ages, uptime, plan tiers, key labels.
    Subtle,
    /// Labels and headings.
    Dim,
    /// PIDs and footer status.
    Faint,
    /// Placeholders and unknown values.
    Shade,
    /// Empty meter cells, card borders, tree connectors.
    Track,
    /// Header rules.
    Rule,
    /// Models, the shell state, the brand mark.
    Accent,
    /// Working, healthy meters, output deltas.
    Green,
    /// Waiting, meters from 60%.
    Yellow,
    /// Errors, stale data, meters from 90%.
    Red,
    /// Suspended, the running tool.
    Purple,
    /// Quiet subagents.
    Orange,
    /// The provider's own hue, from its spec.
    Provider(Provider),
}

/// Every role, providers last, so a provider hue that matches a semantic
/// colour reads as the semantic role.
pub(super) fn roles() -> impl Iterator<Item = Role> {
    SEMANTIC_ROLES
        .into_iter()
        .chain(Provider::ALL.map(Role::Provider))
}

const SEMANTIC_ROLES: [Role; 15] = [
    Role::Bright,
    Role::Text,
    Role::Soft,
    Role::Subtle,
    Role::Dim,
    Role::Faint,
    Role::Shade,
    Role::Track,
    Role::Rule,
    Role::Accent,
    Role::Green,
    Role::Yellow,
    Role::Red,
    Role::Purple,
    Role::Orange,
];

impl Role {
    /// Roles outside the neutral greys. Used for the color share check.
    pub(super) fn is_accent(self) -> bool {
        !matches!(
            self,
            Self::Bright
                | Self::Text
                | Self::Soft
                | Self::Subtle
                | Self::Dim
                | Self::Faint
                | Self::Shade
                | Self::Track
                | Self::Rule
        )
    }
    pub(super) fn letter(self) -> char {
        match self {
            Self::Bright => 't',
            Self::Text => 'p',
            Self::Soft => 's',
            Self::Subtle => 'd',
            Self::Dim => 'm',
            Self::Faint => 'f',
            Self::Shade => 'h',
            Self::Track => 'k',
            Self::Rule => 'l',
            Self::Accent => 'a',
            Self::Green => 'g',
            Self::Yellow => 'y',
            Self::Red => 'r',
            Self::Purple => 'v',
            Self::Orange => 'o',
            Self::Provider(provider) => provider.spec().colour.letter,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Theme {
    pub(super) palette: Palette,
}

impl Theme {
    pub(super) fn new(palette: Palette) -> Self {
        Self { palette }
    }

    /// Light values keep the dark palette's order of contrast on a light
    /// background: every text role up to `Faint` is at least 4.3:1 on
    /// `#fafafa`, every accent at least 4.8:1.
    pub(super) fn hex(self, role: Role) -> u32 {
        let dark = self.palette != Palette::Light;
        match (role, dark) {
            (Role::Bright, true) => 0xe6e8eb,
            (Role::Bright, false) => 0x1b1f24,
            (Role::Text, true) => 0xd4d7dc,
            (Role::Text, false) => 0x2c3138,
            (Role::Soft, true) => 0xb8bec7,
            (Role::Soft, false) => 0x3e444d,
            (Role::Subtle, true) => 0x9aa1ab,
            (Role::Subtle, false) => 0x525963,
            (Role::Dim, true) => 0x7d848f,
            (Role::Dim, false) => 0x646b76,
            (Role::Faint, true) => 0x737a85,
            (Role::Faint, false) => 0x6f7681,
            (Role::Shade, true) => 0x5c636e,
            (Role::Shade, false) => 0x8d939d,
            (Role::Track, true) => 0x363b44,
            (Role::Track, false) => 0xc5cad1,
            (Role::Rule, true) => 0x2c3038,
            (Role::Rule, false) => 0xdcdfe4,
            (Role::Accent, true) => 0x7aa2f7,
            (Role::Accent, false) => 0x2b62c9,
            (Role::Green, true) => 0x6fcf97,
            (Role::Green, false) => 0x1b7f45,
            (Role::Yellow, true) => 0xe5b84f,
            (Role::Yellow, false) => 0x8f6200,
            (Role::Red, true) => 0xef5350,
            (Role::Red, false) => 0xc62f2b,
            (Role::Purple, true) => 0xc792ea,
            (Role::Purple, false) => 0x8139b5,
            (Role::Orange, true) => 0xd19a66,
            // A desaturated brown, so it never reads as Claude's orange.
            (Role::Orange, false) => 0x8a5a3c,
            (Role::Provider(provider), true) => provider.spec().colour.dark,
            (Role::Provider(provider), false) => provider.spec().colour.light,
        }
    }

    fn rgb(hex: u32) -> Color {
        Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }

    /// The ANSI colour `number` as the terminal is sent it: the theme's 16
    /// colours by their own codes, the others from the 256-colour palette.
    fn ansi(number: u8) -> Color {
        const THEME: [Color; 16] = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ];
        THEME
            .get(usize::from(number))
            .copied()
            .unwrap_or(Color::Indexed(number))
    }

    pub(super) fn color(self, role: Role) -> Option<Color> {
        match self.palette {
            Palette::Dark | Palette::Light => Some(Self::rgb(self.hex(role))),
            Palette::Mono => None,
            Palette::Ansi => match role {
                Role::Bright | Role::Text | Role::Soft | Role::Subtle => None,
                Role::Dim | Role::Faint | Role::Shade | Role::Track | Role::Rule => {
                    Some(Color::DarkGray)
                }
                Role::Green => Some(Color::Green),
                Role::Yellow | Role::Orange => Some(Color::Yellow),
                Role::Red => Some(Color::Red),
                Role::Accent => Some(Color::Blue),
                Role::Purple => Some(Color::Magenta),
                Role::Provider(provider) => Some(Self::ansi(provider.spec().colour.ansi)),
            },
        }
    }

    pub(super) fn s(self, role: Role) -> Style {
        let mut style = Style::default();
        if let Some(color) = self.color(role) {
            style = style.fg(color);
        }
        match (self.palette, role) {
            // Without truecolor greys, weight carries the hierarchy.
            (Palette::Ansi | Palette::Mono, Role::Bright) => style.add_modifier(Modifier::BOLD),
            (Palette::Ansi, Role::Subtle | Role::Shade | Role::Orange) => {
                style.add_modifier(Modifier::DIM)
            }
            (
                Palette::Mono,
                Role::Subtle | Role::Dim | Role::Faint | Role::Shade | Role::Track | Role::Rule,
            ) => style.add_modifier(Modifier::DIM),
            (Palette::Mono, Role::Yellow | Role::Orange | Role::Red) => {
                style.add_modifier(Modifier::BOLD)
            }
            _ => style,
        }
    }

    pub(super) fn bold(self, role: Role) -> Style {
        self.s(role).add_modifier(Modifier::BOLD)
    }

    /// A reported subagent's state: the same hue, softened and italic.
    pub(super) fn soft(self, role: Role) -> Style {
        let style = match self.palette {
            Palette::Dark | Palette::Light => Style::default().fg(Self::rgb(blend(
                self.hex(role),
                self.hex(Role::Shade),
                0.45,
            ))),
            Palette::Ansi => self.s(role).add_modifier(Modifier::DIM),
            Palette::Mono => Style::default(),
        };
        style.add_modifier(Modifier::ITALIC)
    }

    pub(super) fn ground_hex(self, ground: Ground) -> u32 {
        let dark = self.palette != Palette::Light;
        match (ground, dark) {
            (Ground::Page, true) => 0x19191c,
            (Ground::Page, false) => 0xfafafa,
            (Ground::Selected, true) => 0x262c38,
            (Ground::Selected, false) => 0xe3e8f1,
            (Ground::Keycap, true) => 0x30353e,
            (Ground::Keycap, false) => 0xe1e4e9,
        }
    }

    /// A fill the terminal paints. ANSI and mono have none.
    fn ground(self, ground: Ground) -> Option<Color> {
        match self.palette {
            Palette::Dark | Palette::Light => Some(Self::rgb(self.ground_hex(ground))),
            Palette::Ansi | Palette::Mono => None,
        }
    }

    /// The selected row: the only full-width background fill.
    pub(super) fn selected(self) -> Style {
        match self.ground(Ground::Selected) {
            Some(bg) => Style::default().bg(bg),
            None => Style::default().add_modifier(Modifier::REVERSED),
        }
    }

    /// The background of a footer key cap. ANSI and mono use bold keys instead.
    pub(super) fn keycap_bg(self) -> Option<Color> {
        self.ground(Ground::Keycap)
    }

    /// A key in the footer: bright text on a small raised cap.
    pub(super) fn keycap(self) -> Style {
        match self.keycap_bg() {
            Some(bg) => self.s(Role::Bright).bg(bg),
            None => self.bold(Role::Bright),
        }
    }

    pub(super) fn provider(self, provider: Provider) -> Role {
        Role::Provider(provider)
    }

    /// The provider color on secondary details: subagent types, CPU
    /// sparklines and event providers. ANSI's Claude color is the red of
    /// errors and stale data, so there they recede to `Subtle` and only the
    /// group bar, group label and plan name keep the provider color.
    pub(super) fn provider_detail(self, provider: Provider) -> Role {
        if self.palette == Palette::Ansi {
            Role::Subtle
        } else {
            self.provider(provider)
        }
    }

    /// Reverse lookup for style maps and the color share.
    pub(super) fn role_of(self, color: Color) -> Option<Role> {
        roles().find(|&role| {
            self.color(role) == Some(color)
                || (matches!(self.palette, Palette::Dark | Palette::Light)
                    && Some(color)
                        == Some(Self::rgb(blend(
                            self.hex(role),
                            self.hex(Role::Shade),
                            0.45,
                        ))))
        })
    }
}

fn blend(a: u32, b: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let x = ((a >> shift) & 0xff) as f32;
        let y = ((b >> shift) & 0xff) as f32;
        ((x + (y - x) * amount).round() as u32).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// Backgrounds of the truecolor palettes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ground {
    /// What the HTML export and the web page draw on. The terminal paints no
    /// background of its own.
    Page,
    Selected,
    Keycap,
}

/// What the web page may draw in a role, named by the prefix of its custom
/// property. Its bounds hold on every page background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageUse {
    /// Text and marks, at 4.5:1 or more.
    Text,
    /// Marks that carry meaning, never text, at 3:1 or more.
    Mark,
    /// Borders, rules, tracks and connectors only.
    Line,
}

impl PageUse {
    fn prefix(self) -> &'static str {
        match self {
            Self::Text => "fg",
            Self::Mark => "mark",
            Self::Line => "line",
        }
    }
}

impl Role {
    fn page_use(self) -> PageUse {
        match self {
            Self::Faint => PageUse::Mark,
            Self::Shade | Self::Track | Self::Rule => PageUse::Line,
            _ => PageUse::Text,
        }
    }

    /// The role whose colour the page draws this role's text in. The terminal
    /// writes PIDs, placeholders and unknown values in `Faint` and `Shade`,
    /// which fall below 4.5:1 on the page. `Track` and `Rule` draw only lines.
    fn page_text(self) -> Option<Role> {
        match self {
            Self::Faint | Self::Shade => Some(Self::Dim),
            Self::Track | Self::Rule => None,
            _ => Some(self),
        }
    }

    /// The custom property that carries the role in the web page's theme.
    pub(super) fn page_property(self) -> String {
        format!("--{}-{}", self.page_use().prefix(), self.page_name())
    }

    pub(super) fn page_name(self) -> String {
        let name = match self {
            Self::Bright => "bright",
            Self::Text => "text",
            Self::Soft => "soft",
            Self::Subtle => "subtle",
            Self::Dim => "dim",
            Self::Faint => "faint",
            Self::Shade => "shade",
            Self::Track => "track",
            Self::Rule => "rule",
            Self::Accent => "accent",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Orange => "orange",
            Self::Provider(provider) => return format!("provider-{}", provider.id()),
        };
        name.to_owned()
    }
}

/// The web page's theme: the terminal's dark and light roles as custom
/// properties, the browser's colour scheme choosing between them, and
/// `--provider` set on every element with a known `data-provider`. Every role
/// the terminal writes text in has a `--fg-<role>`, so the page colours a
/// cell by its terminal role.
///
/// The page has no ANSI or mono palette and no selected-row fill: `Dim` falls
/// below 4.5:1 on the terminal's fill, so the page outlines the selected row.
pub(crate) fn web_theme_css() -> String {
    use std::fmt::Write as _;
    let block = |palette: Palette, indent: &str| {
        let theme = Theme::new(palette);
        let mut out = format!("{indent}color-scheme: {};\n", palette.name());
        let mut line = |property: &str, hex: u32| {
            let _ = writeln!(out, "{indent}{property}: #{hex:06x};");
        };
        line("--bg-page", theme.ground_hex(Ground::Page));
        for role in roles() {
            line(&role.page_property(), theme.hex(role));
        }
        for role in roles().filter(|role| role.page_use() != PageUse::Text) {
            if let Some(text) = role.page_text() {
                let _ = writeln!(
                    out,
                    "{indent}--fg-{}: var({});",
                    role.page_name(),
                    text.page_property()
                );
            }
        }
        out
    };
    let mut css = String::from(
        "/* Generated from the terminal view's roles. --fg-* may colour text,\n   \
         --mark-* only marks, --line-* only lines. */\n",
    );
    let _ = write!(
        css,
        ":root {{\n{}}}\n\n@media (prefers-color-scheme: light) {{\n  :root {{\n{}  }}\n}}\n\n",
        block(Palette::Dark, "  "),
        block(Palette::Light, "    "),
    );
    // A provider this build does not know keeps a neutral colour.
    let _ = writeln!(
        css,
        "[data-provider] {{\n  --provider: var({});\n}}",
        Role::Subtle.page_property()
    );
    for provider in Provider::ALL {
        let _ = writeln!(
            css,
            "\n[data-provider=\"{}\"] {{\n  --provider: var({});\n}}",
            provider.id(),
            Role::Provider(provider).page_property()
        );
    }
    css
}

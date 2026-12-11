//! The keyboard layout announced to the server.
//!
//! The client names its keyboard layout in Client Core Data (MS-RDPBCGR 2.2.1.3.2) as a Windows
//! keyboard layout identifier (KLID). Windows uses it on the login screen and adds it to a new
//! session; xrdp picks an X keymap from it. Keys are sent as scancodes either way: the layout only
//! decides what they type.
//!
//! GDK names the local layout by its XKB description, such as "German (Neo 2)". The installed
//! XKB rules give its layout and variant codes (`de`, `neo`, in [`rules`]), and
//! [`layouts::XKB_LAYOUTS`] the Windows layout. Anything not found, and layouts Windows has no
//! equivalent for, are announced as 0, which leaves the choice to the server.

mod layouts;
mod rules;

use ironrdp::pdu::gcc::KeyboardType;

use self::layouts::{NONE, XKB_LAYOUTS};

/// The keyboard announced to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Keyboard {
    /// The Windows keyboard layout identifier; 0 lets the server choose.
    pub layout: u32,
    pub kind: KeyboardType,
    pub subtype: u32,
}

/// Japanese (MS-RDPBCGR 2.2.1.3.2 `keyboardLayout`).
const JAPANESE: u32 = 0x0411;

impl Keyboard {
    /// No layout: the server picks one, and an IBM enhanced (101/102-key) keyboard.
    const SERVER_DEFAULT: Self = Self {
        layout: NONE,
        kind: KeyboardType::IBM_ENHANCED,
        subtype: 0,
    };

    /// The keyboard to announce for the local layout `name` (its XKB description), or
    /// [`Self::SERVER_DEFAULT`] when the layout is unknown or Windows has no equivalent.
    pub(super) fn for_layout_name(name: Option<&str>) -> Self {
        let Some(name) = name else {
            tracing::info!("local keyboard layout unknown; the server picks one");
            return Self::SERVER_DEFAULT;
        };
        let Some((layout, variant)) = rules::index().get(name) else {
            tracing::info!(
                name,
                "keyboard layout not in the XKB rules; the server picks one"
            );
            return Self::SERVER_DEFAULT;
        };
        let keyboard = Self::for_windows_layout(windows_layout(layout, variant));
        match layouts::windows_name(keyboard.layout) {
            Some(windows_name) => tracing::info!(
                name,
                layout,
                variant,
                windows_layout = format_args!("{:08X} {windows_name}", keyboard.layout),
                "keyboard layout"
            ),
            None => tracing::info!(
                name,
                layout,
                variant,
                "keyboard layout has no Windows equivalent; the server picks one"
            ),
        }
        keyboard
    }

    /// The keyboard for Windows layout `layout`. Japanese layouts get the Japanese 106/109-key
    /// keyboard (type 7, subtype 2, as Windows configures one locally: Microsoft KB 927824).
    /// With the 101/102-key type, Windows maps the Japanese layout as a 101-key keyboard: ¥, 変換
    /// and かな type nothing, and the symbol keys move to their US places.
    fn for_windows_layout(layout: u32) -> Self {
        let (kind, subtype) = if layout & 0xFFFF == JAPANESE {
            (KeyboardType::JAPANESE, 2)
        } else {
            (KeyboardType::IBM_ENHANCED, 0)
        };
        Self {
            layout,
            kind,
            subtype,
        }
    }
}

/// The Windows layout for XKB `layout` and `variant` (empty for none): the variant's row, else
/// the layout's, else [`NONE`].
fn windows_layout(layout: &str, variant: &str) -> u32 {
    let row = |variant: &str| {
        XKB_LAYOUTS
            .binary_search_by(|(l, v, _)| (*l, *v).cmp(&(layout, variant)))
            .ok()
            .map(|index| XKB_LAYOUTS[index].2)
    };
    row(variant).or_else(|| row("")).unwrap_or(NONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variant_gets_its_own_row_or_its_layouts() {
        assert_eq!(windows_layout("us", ""), 0x0409);
        assert_eq!(windows_layout("us", "dvorak"), 0x0001_0409);
        assert_eq!(windows_layout("de", ""), 0x0407);
        // No row: the layout's.
        assert_eq!(windows_layout("de", "T3"), 0x0407);
        assert_eq!(windows_layout("de", "nodeadkeys"), 0x0407);
        // No Windows equivalent.
        assert_eq!(windows_layout("de", "neo"), NONE);
        assert_eq!(windows_layout("xx", ""), NONE);
        assert_eq!(windows_layout("xx", "dvorak"), NONE);
    }

    #[test]
    fn variants_of_another_language_get_their_own_layout() {
        // English on a French or Hindi base layout types US.
        assert_eq!(windows_layout("ca", ""), 0x1009);
        assert_eq!(windows_layout("ca", "eng"), 0x0409);
        assert_eq!(windows_layout("in", "eng"), 0x4009);
        assert_eq!(windows_layout("de", "us"), 0x0409);
        // Phonetic Russian on a Latin layout: Windows' phonetic Russian.
        assert_eq!(windows_layout("us", "rus"), 0x0002_0419);
        assert_eq!(windows_layout("de", "ru"), 0x0002_0419);
    }

    #[test]
    fn other_arrangements_are_not_announced_as_their_layout() {
        assert_eq!(windows_layout("us", "colemak"), 0x0006_0409);
        assert_eq!(windows_layout("no", "colemak"), 0x0006_0409);
        assert_eq!(windows_layout("latam", "dvorak"), 0x0001_0409);
        assert_eq!(windows_layout("us", "dvorak-mac"), 0x0001_0409);
        for (layout, variant) in [
            ("us", "colemak_dh"),
            ("gb", "colemak_dh"),
            ("us", "workman"),
            ("us", "norman"),
            ("us", "dvp"),
            ("pl", "dvp"),
            ("de", "bone"),
            ("hu", "qwerty"),
        ] {
            assert_eq!(windows_layout(layout, variant), NONE, "{layout}({variant})");
        }
    }

    #[test]
    fn layouts_match_the_windows_key_maps() {
        // The Windows layout with the same letters on the same keys, not the one named alike.
        assert_eq!(windows_layout("am", ""), 0x0003_042B); // Typewriter: ճ փ ջ on Q W A
        assert_eq!(windows_layout("am", "eastern"), 0x042B);
        assert_eq!(windows_layout("ge", ""), 0x0001_0437); // QWERTY: ქ on Q
        assert_eq!(windows_layout("in", ""), 0x0439); // InScript: ॊ left of 1
        assert_eq!(windows_layout("lt", ""), 0x0001_0427); // ą č on 1 2
        assert_eq!(windows_layout("lt", "std"), 0x0002_0427); // LST 1582: ą on Q
        assert_eq!(windows_layout("lt", "ibm"), 0x0427);
        assert_eq!(windows_layout("mt", ""), 0x0001_043A); // UK-based, 48 keys
        assert_eq!(windows_layout("mt", "us"), 0x043A); // US-based, 47 keys
        // Only AltGr characters or dead keys differ: the layout's own row.
        assert_eq!(windows_layout("es", "nodeadkeys"), 0x040A);
        assert_eq!(windows_layout("gr", "simple"), 0x0408);
        assert_eq!(windows_layout("ee", "nodeadkeys"), 0x0425);
        // No Windows layout has the same keys.
        assert_eq!(windows_layout("bd", ""), NONE); // Jatiya: ি on D
        assert_eq!(windows_layout("de", "qwerty"), NONE);
        assert_eq!(windows_layout("lt", "us"), NONE);
    }

    #[test]
    fn japanese_gets_the_japanese_keyboard_type() {
        let keyboard = Keyboard::for_windows_layout(windows_layout("jp", ""));
        assert_eq!(keyboard.layout, JAPANESE);
        assert_eq!(keyboard.kind, KeyboardType::JAPANESE);
        assert_eq!(keyboard.subtype, 2);
        let german = Keyboard::for_windows_layout(0x0407);
        assert_eq!(german.kind, KeyboardType::IBM_ENHANCED);
        assert_eq!(german.subtype, 0);
    }

    #[test]
    fn unknown_names_leave_the_choice_to_the_server() {
        assert_eq!(Keyboard::for_layout_name(None), Keyboard::SERVER_DEFAULT);
        assert_eq!(
            Keyboard::for_layout_name(Some("No Such Layout (Test)")),
            Keyboard::SERVER_DEFAULT
        );
    }

    /// The installed rules, or `None` where xkeyboard-config isn't installed.
    fn installed() -> Option<&'static rules::RulesIndex> {
        Some(rules::index()).filter(|index| !index.is_empty())
    }

    #[test]
    fn installed_rules_name_common_layouts() {
        let Some(index) = installed() else { return };
        let resolve = |name: &str| {
            let (layout, variant) = &index[name];
            windows_layout(layout, variant)
        };
        assert_eq!(resolve("English (US)"), 0x0409);
        assert_eq!(resolve("English (UK)"), 0x0809);
        assert_eq!(resolve("English (Canada)"), 0x0409);
        assert_eq!(resolve("German"), 0x0407);
        assert_eq!(resolve("French"), 0x040C);
        assert_eq!(resolve("English (Dvorak)"), 0x0001_0409);
        assert_eq!(resolve("English (Colemak-DH)"), NONE);
        assert_eq!(resolve("Japanese"), JAPANESE);
    }

    /// Words in a variant's description that mean it places keys differently from its layout.
    const ARRANGEMENTS: &[&str] = &[
        "3l", "bepo", "bone", "capewell", "carpalx", "colemak", "diktor", "drix", "dvorak", "ergo",
        "koy", "lefty", "nativo", "neo", "norman", "noted", "phonetic", "qwerty", "rulemak",
        "workman", "yazherty",
    ];

    #[test]
    fn arrangement_variants_have_rows() {
        let Some(index) = installed() else { return };
        let mut missing: Vec<String> = index
            .iter()
            .filter(|(_, (layout, variant))| {
                !variant.is_empty() && windows_layout(layout, "") != NONE
            })
            .filter(|(description, _)| {
                description
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| ARRANGEMENTS.contains(&word))
            })
            .filter(|(_, (layout, variant))| {
                !XKB_LAYOUTS
                    .iter()
                    .any(|(l, v, _)| l == layout && v == variant)
            })
            .map(|(description, (layout, variant))| format!("{layout}({variant}) {description}"))
            .collect();
        missing.sort();
        assert!(
            missing.is_empty(),
            "variants that need a row in XKB_LAYOUTS:\n{}",
            missing.join("\n")
        );
    }
}

//! `.rdp` files, as written by Windows' Remote Desktop Connection, RD Web Access or a broker:
//! importing one as a new connection, and exporting a connection as one.
//!
//! Only what a [`Profile`] can hold carries over. Settings Remotini can't honour are reported in
//! plain words ([`Imported::not_imported`]); the rest (window size, colour depth, …) don't apply to
//! Remotini and are dropped silently. A saved password is never imported: mstsc encrypts it for the
//! Windows account that saved it.

use std::path::Path;

use anyhow::Context as _;
use ironrdp_propertyset::PropertySet;

use super::{Monitors, Profile, ShortcutMode, SignIn};
use crate::session::{DEFAULT_RDP_PORT, Effects, Reconnect, VisualEffects};

/// A connection read from a `.rdp` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    pub profile: Profile,
    /// Settings in the file that Remotini can't honour, in plain words.
    pub not_imported: Vec<&'static str>,
}

/// Reads `path`; the connection is named after the file. `local_monitors` is as for [`import`].
pub fn import_file(path: &Path, local_monitors: &[String]) -> anyhow::Result<Imported> {
    let bytes = std::fs::read(path).with_context(|| format!("Reading {}", path.display()))?;
    let mut imported =
        import(&decode(&bytes), local_monitors).context("The file has no computer address")?;
    if let Some(stem) = path.file_stem() {
        imported.profile.name = stem.to_string_lossy().into_owned();
    }
    Ok(imported)
}

/// mstsc writes UTF-16LE with a byte-order mark; other tools write UTF-8, and some UTF-16LE
/// without a mark.
pub fn decode(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        // ASCII text as UTF-16LE: every second byte is zero.
        [_, 0, _, 0, ..] => utf16(bytes, u16::from_le_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| read(pair))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Parses the text of a `.rdp` file; `None` without a computer address.
///
/// `local_monitors` are this computer's monitors by connector name, primary first. The file's
/// `selectedmonitors` are Windows display numbers (`mstsc /l`), which mean nothing here; they are
/// read as positions in this list, which is only an approximation.
pub fn import(text: &str, local_monitors: &[String]) -> Option<Imported> {
    // Keys are case-insensitive in practice, and unknown types (`b:` for binary) are skipped.
    let normalized: String = text
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.trim().split_once(':')?;
            let (ty, _) = rest.split_once(':')?;
            matches!(ty, "i" | "s").then(|| format!("{}:{rest}\n", key.trim().to_ascii_lowercase()))
        })
        .collect();
    let props = ironrdp_rdpfile::parse(&normalized).properties;
    let text_of = |key: &str| {
        props
            .get::<&str>(key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let int_of = |key: &str| props.get::<i64>(key);

    let mut profile = Profile::default();
    let mut not_imported = Vec::new();

    let address = text_of("full address").or_else(|| text_of("alternate full address"))?;
    profile.host = with_port(&address, int_of("server port"));
    profile.name = profile.host.clone();
    profile.username = match (text_of("username"), text_of("domain")) {
        (Some(user), Some(domain)) if !user.contains(['\\', '@']) => format!("{domain}\\{user}"),
        (Some(user), _) => user,
        (None, _) => String::new(),
    };
    // NLA off: sign in on the remote login screen.
    if int_of("enablecredsspsupport") == Some(0) {
        profile.sign_in = SignIn::LoginScreen;
    }
    if int_of("enablerdsaadauth") == Some(1) {
        profile.sign_in = SignIn::Entra;
    }

    profile.fullscreen = int_of("screen mode id") == Some(2);
    // Remotini can't span one window over several monitors; a window per monitor is the closest.
    if int_of("use multimon") == Some(1) || int_of("span monitors") == Some(1) {
        let selected = text_of("selectedmonitors");
        let positions: Vec<Option<&String>> = selected
            .iter()
            .flat_map(|ids| ids.split(','))
            .map(|id| local_monitors.get(id.trim().parse::<usize>().ok()?))
            .collect();
        if positions.contains(&None) {
            not_imported.push("monitors this computer doesn't have");
        }
        profile.monitors = match Monitors::chosen(positions.into_iter().flatten()) {
            Monitors::Single => Monitors::All,
            chosen => chosen,
        };
    }
    if let Some(mode) = int_of("audiomode") {
        // 0: play here, 1: leave on the remote computer, 2: don't play.
        profile.audio = mode == 0;
    }
    if let Some(on) = int_of("audiocapturemode") {
        profile.microphone = on != 0;
    }
    // `*` is every camera; Remotini offers the default one. Other values name cameras.
    if text_of("camerastoredirect").is_some_and(|cameras| !cameras.starts_with('-')) {
        profile.camera = true;
    }
    if let Some(on) = int_of("redirectclipboard") {
        profile.clipboard = on != 0;
    }
    if let Some(hook) = int_of("keyboardhook") {
        // 0: this computer, 1: the remote computer, 2: only in full screen.
        profile.shortcuts = match hook {
            0 => ShortcutMode::Local,
            1 => ShortcutMode::Remote,
            _ => ShortcutMode::Fullscreen,
        };
    }
    if let Some(on) = int_of("autoreconnection enabled") {
        profile.reconnect.enabled = on != 0;
    }
    if let Some(retries) = int_of("autoreconnect max retries").filter(|&n| n > 0) {
        profile.reconnect.minutes =
            u32::try_from(retries).map_or(Reconnect::MAX_MINUTES, minutes_for_retries);
    }
    profile.visual_effects = visual_effects(&props);

    let gateway = text_of("gatewayhostname").is_some()
        && int_of("gatewayusagemethod").is_some_and(|m| m == 1 || m == 2);
    let checks = [
        (gateway, "RD Gateway"),
        (
            text_of("loadbalanceinfo").is_some(),
            "connection broker routing",
        ),
        (
            int_of("remoteapplicationmode") == Some(1),
            "RemoteApp programs",
        ),
        (text_of("drivestoredirect").is_some(), "drives"),
        (int_of("redirectprinters") == Some(1), "printers"),
        (
            int_of("redirectsmartcards") == Some(1) || int_of("redirectsmartcard") == Some(1),
            "smart cards",
        ),
    ];
    not_imported.extend(checks.iter().filter(|(on, _)| *on).map(|&(_, what)| what));

    Some(Imported {
        profile,
        not_imported,
    })
}

/// `.rdp` files count reconnect attempts; Remotini keeps trying for a time. Its retries come every
/// 15 s once the backoff is spent, so a minute holds four.
const RETRIES_PER_MINUTE: u32 = 4;

/// The minutes of trying that `retries` attempts cover, within the form's range.
fn minutes_for_retries(retries: u32) -> u32 {
    retries
        .div_ceil(RETRIES_PER_MINUTE)
        .clamp(1, Reconnect::MAX_MINUTES)
}

/// `address`, with `server port` added when the address names none.
fn with_port(address: &str, port: Option<i64>) -> String {
    let named = address.starts_with('[') && address.contains("]:")
        || !address.starts_with('[') && address.matches(':').count() == 1;
    match port.filter(|&p| p > 0 && p != i64::from(DEFAULT_RDP_PORT) && p <= 65535) {
        Some(port) if !named => {
            if address.contains(':') && !address.starts_with('[') {
                format!("[{address}]:{port}")
            } else {
                format!("{address}:{port}")
            }
        }
        _ => address.to_owned(),
    }
}

/// The effect keys and which way each one turns its effect on.
const EFFECT_KEYS: [(&str, bool); 7] = [
    ("disable wallpaper", false),
    ("allow font smoothing", true),
    ("allow desktop composition", true),
    ("disable full window drag", false),
    ("disable menu anims", false),
    ("disable themes", false),
    ("disable cursor setting", false),
];

fn effect_fields(effects: &mut Effects) -> [&mut bool; 7] {
    [
        &mut effects.wallpaper,
        &mut effects.font_smoothing,
        &mut effects.desktop_composition,
        &mut effects.full_window_drag,
        &mut effects.menu_animations,
        &mut effects.themes,
        &mut effects.cursor_shadow,
    ]
}

/// `connection type:i:7` (detect automatically) is Automatic, whatever effects the file lists,
/// since Windows ignores them then. Any other link type picks the preset for that link; effect
/// keys that differ from the preset make it Custom. A file with neither keeps the default.
fn visual_effects(props: &PropertySet) -> VisualEffects {
    let int_of = |key: &str| props.get::<i64>(key);
    let link = int_of("connection type");
    let preset = match link {
        Some(7) => return VisualEffects::Automatic,
        Some(1 | 2) => VisualEffects::Minimal,
        Some(3 | 4) => VisualEffects::Balanced,
        _ => VisualEffects::Full,
    };
    let mut effects = preset.effects();
    let mut listed = false;
    for ((key, on_when_set), field) in EFFECT_KEYS.iter().zip(effect_fields(&mut effects)) {
        if let Some(value) = int_of(key) {
            *field = (value != 0) == *on_when_set;
            listed = true;
        }
    }
    if link.is_none() && !listed {
        VisualEffects::default()
    } else if effects == preset.effects() {
        preset
    } else {
        VisualEffects::Custom(effects)
    }
}

/// `profile` as a `.rdp` file that Remote Desktop Connection opens: UTF-16LE with a byte-order
/// mark and CRLF line ends, as mstsc writes them. The password is never written.
///
/// Chosen monitors are numbered by their position in `local_monitors`, as [`import`] reads them;
/// chosen monitors that aren't connected are left out.
pub fn export(profile: &Profile, local_monitors: &[String]) -> Vec<u8> {
    let mut props = PropertySet::new();
    let flag = |on: bool| i64::from(on);
    props.insert("full address", profile.host.as_str());
    if !profile.username.is_empty() {
        props.insert("username", profile.username.as_str());
    }
    props.insert("screen mode id", if profile.fullscreen { 2 } else { 1 });
    props.insert("use multimon", flag(profile.monitors != Monitors::Single));
    if let Monitors::Chosen(names) = &profile.monitors {
        let ids: Vec<String> = names
            .iter()
            .filter_map(|name| local_monitors.iter().position(|local| local == name))
            .map(|position| position.to_string())
            .collect();
        if !ids.is_empty() {
            props.insert("selectedmonitors", ids.join(","));
        }
    }
    props.insert("dynamic resolution", 1);
    props.insert("session bpp", 32);
    props.insert("audiomode", if profile.audio { 0 } else { 2 });
    props.insert("audiocapturemode", flag(profile.microphone));
    if profile.camera {
        props.insert("camerastoredirect", "*");
    }
    props.insert("redirectclipboard", flag(profile.clipboard));
    props.insert(
        "keyboardhook",
        match profile.shortcuts {
            ShortcutMode::Local => 0,
            ShortcutMode::Remote => 1,
            ShortcutMode::Fullscreen => 2,
        },
    );
    props.insert("autoreconnection enabled", flag(profile.reconnect.enabled));
    props.insert(
        "autoreconnect max retries",
        i64::from(profile.reconnect.minutes * RETRIES_PER_MINUTE),
    );
    match profile.sign_in {
        SignIn::Password => {}
        SignIn::LoginScreen => {
            props.insert("enablecredsspsupport", 0);
        }
        SignIn::Entra => {
            props.insert("enablerdsaadauth", 1);
        }
    }
    let link = match profile.visual_effects {
        VisualEffects::Automatic => 7,
        VisualEffects::Full | VisualEffects::Custom(_) => 6,
        VisualEffects::Balanced => 4,
        VisualEffects::Minimal => 1,
    };
    props.insert("connection type", link);
    if profile.visual_effects == VisualEffects::Automatic {
        props.insert("networkautodetect", 1);
        props.insert("bandwidthautodetect", 1);
    }
    let mut effects = profile.visual_effects.effects();
    for ((key, on_when_set), on) in EFFECT_KEYS.iter().zip(effect_fields(&mut effects)) {
        props.insert(*key, flag(*on == *on_when_set));
    }

    let text = ironrdp_rdpfile::write(&props).replace('\n', "\r\n");
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

/// A file name to export `profile` to: its name with path separators and control characters
/// replaced, and the `.rdp` extension.
pub fn file_name(profile: &Profile) -> String {
    let cleaned: String = profile
        .name
        .trim()
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        format!("connection{cleaned}.rdp")
    } else {
        format!("{cleaned}.rdp")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn export_file_names() {
        let named = |name: &str| {
            file_name(&Profile {
                name: name.to_owned(),
                ..Profile::default()
            })
        };
        assert_eq!(named("Office PC"), "Office PC.rdp");
        assert_eq!(named("a/b\\c"), "a-b-c.rdp");
        assert_eq!(named(".hidden"), "connection.hidden.rdp");
        assert_eq!(named("  "), "connection.rdp");
    }

    use super::*;

    /// This computer's monitors, primary first.
    const LOCAL: &[String] = &[];

    fn local() -> Vec<String> {
        vec!["eDP-1".into(), "DP-1".into(), "HDMI-A-1".into()]
    }

    /// The layout of a file saved by Remote Desktop Connection (Windows 11), with made-up names.
    const MSTSC: &str = "screen mode id:i:2\r\nuse multimon:i:0\r\ndesktopwidth:i:1024\r\n\
        desktopheight:i:768\r\nsession bpp:i:99\r\ncompression:i:1\r\nkeyboardhook:i:2\r\n\
        displayconnectionbar:i:1\r\ndisable wallpaper:i:1\r\ndisable full window drag:i:1\r\n\
        allow desktop composition:i:0\r\nallow font smoothing:i:0\r\ndisable menu anims:i:1\r\n\
        disable themes:i:0\r\ndisable cursor setting:i:0\r\nbitmapcachepersistenable:i:1\r\n\
        full address:s:desk-01.example.local\r\naudiomode:i:0\r\naudiocapturemode:i:1\r\n\
        redirectprinters:i:1\r\nredirectsmartcard:i:0\r\nredirectcomports:i:0\r\n\
        redirectsmartcards:i:0\r\nredirectclipboard:i:1\r\nredirectposdevices:i:0\r\n\
        autoreconnection enabled:i:1\r\nauthentication level:i:0\r\nprompt for credentials:i:1\r\n\
        negotiate security layer:i:1\r\nremoteapplicationmode:i:0\r\nalternate shell:s:\r\n\
        shell working directory:s:\r\ngatewayhostname:s:\r\ngatewayusagemethod:i:4\r\n\
        gatewaycredentialssource:i:4\r\ngatewayprofileusagemethod:i:0\r\nprecommand:s:\r\n\
        promptcredentialonce:i:1\r\ndrivestoredirect:s:\r\n\
        password 51:b:01000000D08C9DDF0115D1118C7A00C04FC297EB\r\n";

    #[test]
    fn imports_an_mstsc_file() {
        let imported = import(MSTSC, LOCAL).unwrap();
        let p = &imported.profile;
        assert_eq!(p.host, "desk-01.example.local");
        assert_eq!(p.username, "");
        assert_eq!(p.sign_in, SignIn::Password);
        assert_eq!(p.monitors, Monitors::Single);
        assert!(p.fullscreen);
        assert!(p.audio && p.clipboard && p.microphone && !p.camera);
        assert_eq!(p.shortcuts, ShortcutMode::Fullscreen);
        assert!(p.reconnect.enabled);
        assert_eq!(
            p.visual_effects,
            VisualEffects::Custom(Effects {
                themes: true,
                cursor_shadow: true,
                ..Effects::MINIMAL
            })
        );
        assert_eq!(imported.not_imported, ["printers"]);
    }

    #[test]
    fn decodes_every_encoding() {
        let text = "full address:s:10.0.0.5\r\n";
        let utf16le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let utf16be: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        for bytes in [
            [&[0xFF, 0xFE][..], &utf16le].concat(),
            [&[0xFE, 0xFF][..], &utf16be].concat(),
            utf16le.clone(),
            [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
            text.as_bytes().to_vec(),
        ] {
            assert_eq!(
                import(&decode(&bytes), LOCAL).unwrap().profile.host,
                "10.0.0.5"
            );
        }
    }

    #[test]
    fn addresses_users_and_features() {
        let text = "Full Address:s:host\nServer Port:i:4000\nusername:s:jdoe\ndomain:s:CORP\n\
                    use multimon:i:1\nenablecredsspsupport:i:0\nconnection type:i:2\n\
                    gatewayhostname:s:gw.example.com\ngatewayusagemethod:i:1\n\
                    loadbalanceinfo:s:tsv://MS Terminal Services Plugin.1.Desk\n\
                    remoteapplicationmode:i:1\nautoreconnect max retries:i:50\n";
        let imported = import(text, LOCAL).unwrap();
        let p = &imported.profile;
        assert_eq!(p.host, "host:4000");
        assert_eq!(p.username, "CORP\\jdoe");
        assert_eq!(p.monitors, Monitors::All);
        assert_eq!(p.sign_in, SignIn::LoginScreen);
        assert_eq!(p.visual_effects, VisualEffects::Minimal);
        assert_eq!(p.reconnect.minutes, 13);
        assert_eq!(
            imported.not_imported,
            [
                "RD Gateway",
                "connection broker routing",
                "RemoteApp programs"
            ]
        );
        assert!(import("username:s:jdoe\n", LOCAL).is_none(), "no address");
        assert_eq!(
            with_port("h:3390", Some(4000)),
            "h:3390",
            "the address wins"
        );
        assert_eq!(with_port("fe80::1", Some(4000)), "[fe80::1]:4000");
        assert_eq!(with_port("h", Some(3389)), "h");
    }

    #[test]
    fn entra_sign_in_round_trips() {
        let p = import("full address:s:pc-42\nenablerdsaadauth:i:1\n", LOCAL)
            .unwrap()
            .profile;
        assert_eq!(p.sign_in, SignIn::Entra);
        let text = decode(&export(&p, LOCAL));
        assert!(text.contains("enablerdsaadauth:i:1\r\n"));
        assert_eq!(import(&text, LOCAL).unwrap().profile.sign_in, SignIn::Entra);
    }

    #[test]
    fn export_round_trips() {
        let mut profile = import(MSTSC, LOCAL).unwrap().profile;
        profile.username = "CORP\\jdoe".to_owned();
        profile.monitors = Monitors::All;
        profile.shortcuts = ShortcutMode::Remote;
        profile.sign_in = SignIn::LoginScreen;
        profile.reconnect.minutes = 7;
        profile.visual_effects = VisualEffects::Balanced;
        let bytes = export(&profile, LOCAL);
        assert_eq!(&bytes[..2], [0xFF, 0xFE], "UTF-16LE with a byte-order mark");
        let text = decode(&bytes);
        assert!(text.contains("full address:s:desk-01.example.local\r\n"));
        assert!(!text.to_lowercase().contains("password"));
        let back = import(&text, LOCAL).unwrap();
        assert_eq!(back.profile, profile);
        assert!(back.not_imported.is_empty());
    }

    #[test]
    fn monitors_and_full_screen() {
        let local = local();
        let read = |text: &str| import(&format!("full address:s:h\n{text}"), &local).unwrap();
        let windowed = read("screen mode id:i:1\n").profile;
        assert_eq!(
            (windowed.monitors, windowed.fullscreen),
            (Monitors::Single, false)
        );
        assert_eq!(read("use multimon:i:1\n").profile.monitors, Monitors::All);
        assert_eq!(read("span monitors:i:1\n").profile.monitors, Monitors::All);
        let chosen = read("use multimon:i:1\nselectedmonitors:s:2, 0\n");
        assert_eq!(
            chosen.profile.monitors,
            Monitors::Chosen(vec!["HDMI-A-1".into(), "eDP-1".into()])
        );
        assert!(chosen.not_imported.is_empty());
        let missing = read("use multimon:i:1\nselectedmonitors:s:1,7\n");
        assert_eq!(
            missing.profile.monitors,
            Monitors::Chosen(vec!["DP-1".into()])
        );
        assert_eq!(
            missing.not_imported,
            ["monitors this computer doesn't have"]
        );
        assert_eq!(
            read("use multimon:i:1\nselectedmonitors:s:9\n")
                .profile
                .monitors,
            Monitors::All,
            "none of the chosen monitors is here"
        );
        assert_eq!(
            read("selectedmonitors:s:1\n").profile.monitors,
            Monitors::Single,
            "ignored without multimon"
        );

        let mut profile = read("").profile;
        profile.fullscreen = true;
        profile.monitors = Monitors::Chosen(vec!["DP-1".into(), "DP-9".into(), "eDP-1".into()]);
        let text = decode(&export(&profile, &local));
        assert!(text.contains("screen mode id:i:2\r\n"));
        assert!(text.contains("use multimon:i:1\r\n"));
        assert!(text.contains("selectedmonitors:s:1,0\r\n"), "{text}");
        let back = import(&text, &local).unwrap().profile;
        assert_eq!(
            back.monitors,
            Monitors::Chosen(vec!["DP-1".into(), "eDP-1".into()])
        );
        assert!(back.fullscreen);
    }

    #[test]
    fn visual_effects_round_trip() {
        for visual_effects in [
            VisualEffects::Automatic,
            VisualEffects::Full,
            VisualEffects::Balanced,
            VisualEffects::Minimal,
            VisualEffects::Custom(Effects {
                wallpaper: false,
                ..Effects::FULL
            }),
        ] {
            let mut profile = import("full address:s:h\n", LOCAL).unwrap().profile;
            profile.visual_effects = visual_effects;
            let text = decode(&export(&profile, LOCAL));
            assert_eq!(
                import(&text, LOCAL).unwrap().profile.visual_effects,
                visual_effects
            );
            assert_eq!(
                text.contains("networkautodetect:i:1"),
                visual_effects == VisualEffects::Automatic
            );
        }
    }

    #[test]
    fn detect_automatically_ignores_listed_effects() {
        let text = "full address:s:h\nconnection type:i:7\ndisable wallpaper:i:1\n";
        assert_eq!(
            import(text, LOCAL).unwrap().profile.visual_effects,
            VisualEffects::Automatic
        );
        assert_eq!(
            import("full address:s:h\n", LOCAL)
                .unwrap()
                .profile
                .visual_effects,
            VisualEffects::Automatic,
            "no link type and no effects: the default"
        );
        assert_eq!(
            import(
                "full address:s:h\nconnection type:i:4\ndisable themes:i:1\n",
                LOCAL
            )
            .unwrap()
            .profile
            .visual_effects,
            VisualEffects::Custom(Effects {
                themes: false,
                ..Effects::BALANCED
            })
        );
    }

    #[test]
    fn imports_from_disk_named_after_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Lab server.rdp");
        std::fs::write(
            &path,
            export(
                &import("full address:s:10.1.2.3\n", LOCAL).unwrap().profile,
                LOCAL,
            ),
        )
        .unwrap();
        let imported = import_file(&path, LOCAL).unwrap();
        assert_eq!(imported.profile.name, "Lab server");
        assert_eq!(imported.profile.host, "10.1.2.3");
    }
}

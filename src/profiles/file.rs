//! The TOML format of a saved connection.
//!
//! The engine's settings types ([`VisualEffects`], [`Effects`], [`Reconnect`]) have no serde
//! derives: this module owns the format, so changing the engine's types cannot silently change
//! what is written or read. The conversions destructure every struct, so a field added on either
//! side fails to compile until it is mapped here. Missing keys, at any level, take their defaults;
//! unknown keys are ignored.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{Monitors, Profile, ShortcutMode, SignIn};
use crate::capture::DeviceChoice;
use crate::session::{Effects, Reconnect, SharedFolder, VisualEffects};

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ProfileFile {
    name: String,
    host: String,
    username: String,
    sign_in: SignIn,
    monitors: MonitorsFile,
    /// Only with `monitors = "chosen"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chosen_monitors: Vec<String>,
    fullscreen: bool,
    visual_effects: VisualEffectsFile,
    clipboard: bool,
    audio: bool,
    udp: bool,
    microphone: bool,
    /// Node name; omitted for the system default.
    #[serde(skip_serializing_if = "Option::is_none")]
    microphone_device: Option<String>,
    camera: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    camera_device: Option<String>,
    shortcuts: ShortcutMode,
    password_saved: bool,
    stay_signed_in: bool,
    sign_in_saved: bool,
    reconnect: ReconnectFile,
    prevent_lock: bool,
    /// Only with `visual_effects = "custom"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    effects: Option<EffectsFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    shared_folders: Vec<SharedFolderFile>,
}

impl Default for ProfileFile {
    fn default() -> Self {
        Self::from(&Profile::default())
    }
}

impl From<&Profile> for ProfileFile {
    fn from(profile: &Profile) -> Self {
        let Profile {
            name,
            host,
            username,
            sign_in,
            monitors,
            fullscreen,
            visual_effects,
            clipboard,
            audio,
            udp,
            microphone,
            microphone_device,
            camera,
            camera_device,
            shortcuts,
            reconnect,
            prevent_lock,
            shared_folders,
            password_saved,
            stay_signed_in,
            sign_in_saved,
        } = profile;
        let (monitors, chosen_monitors) = match monitors {
            Monitors::Single => (MonitorsFile::Single, Vec::new()),
            Monitors::All => (MonitorsFile::All, Vec::new()),
            Monitors::Chosen(names) => (MonitorsFile::Chosen, names.clone()),
        };
        let (mode, effects) = match *visual_effects {
            VisualEffects::Automatic => (VisualEffectsFile::Automatic, None),
            VisualEffects::Full => (VisualEffectsFile::Full, None),
            VisualEffects::Balanced => (VisualEffectsFile::Balanced, None),
            VisualEffects::Minimal => (VisualEffectsFile::Minimal, None),
            VisualEffects::Custom(effects) => (VisualEffectsFile::Custom, Some(effects.into())),
        };
        Self {
            name: name.clone(),
            host: host.clone(),
            username: username.clone(),
            sign_in: *sign_in,
            monitors,
            chosen_monitors,
            fullscreen: *fullscreen,
            visual_effects: mode,
            clipboard: *clipboard,
            audio: *audio,
            udp: *udp,
            microphone: *microphone,
            microphone_device: device_id(microphone_device),
            camera: *camera,
            camera_device: device_id(camera_device),
            shortcuts: *shortcuts,
            password_saved: *password_saved,
            stay_signed_in: *stay_signed_in,
            sign_in_saved: *sign_in_saved,
            reconnect: (*reconnect).into(),
            prevent_lock: *prevent_lock,
            effects,
            shared_folders: shared_folders.iter().map(SharedFolderFile::from).collect(),
        }
    }
}

impl From<ProfileFile> for Profile {
    fn from(file: ProfileFile) -> Self {
        let ProfileFile {
            name,
            host,
            username,
            sign_in,
            monitors,
            chosen_monitors,
            fullscreen,
            visual_effects,
            clipboard,
            audio,
            udp,
            microphone,
            microphone_device,
            camera,
            camera_device,
            shortcuts,
            password_saved,
            stay_signed_in,
            sign_in_saved,
            reconnect,
            prevent_lock,
            effects,
            shared_folders,
        } = file;
        let monitors = match monitors {
            MonitorsFile::Single => Monitors::Single,
            MonitorsFile::All => Monitors::All,
            MonitorsFile::Chosen => Monitors::chosen(chosen_monitors),
        };
        let visual_effects = match visual_effects {
            VisualEffectsFile::Automatic => VisualEffects::Automatic,
            VisualEffectsFile::Full => VisualEffects::Full,
            VisualEffectsFile::Balanced => VisualEffects::Balanced,
            VisualEffectsFile::Minimal => VisualEffects::Minimal,
            VisualEffectsFile::Custom => {
                VisualEffects::Custom(effects.map_or(Effects::FULL, Effects::from))
            }
        };
        // As the form writes them, so a hand-edited file doesn't show as changed when opened.
        let host = host.trim().to_owned();
        let name = match name.trim() {
            "" => host.clone(),
            name => name.to_owned(),
        };
        Self {
            name,
            host,
            username: username.trim().to_owned(),
            sign_in,
            monitors,
            fullscreen,
            visual_effects,
            clipboard,
            audio,
            udp,
            microphone,
            microphone_device: device_choice(microphone_device),
            camera,
            camera_device: device_choice(camera_device),
            shortcuts,
            reconnect: reconnect.into(),
            prevent_lock,
            shared_folders: shared_folders
                .into_iter()
                .filter_map(SharedFolderFile::into_folder)
                .collect(),
            password_saved,
            stay_signed_in,
            sign_in_saved,
        }
    }
}

fn device_id(choice: &DeviceChoice) -> Option<String> {
    match choice {
        DeviceChoice::Default => None,
        DeviceChoice::Device(id) => Some(id.clone()),
    }
}

fn device_choice(id: Option<String>) -> DeviceChoice {
    id.filter(|id| !id.is_empty())
        .map_or(DeviceChoice::Default, DeviceChoice::Device)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
enum MonitorsFile {
    #[default]
    Single,
    All,
    /// The connector names are in `chosen_monitors`.
    Chosen,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
enum VisualEffectsFile {
    #[default]
    Automatic,
    Full,
    Balanced,
    Minimal,
    Custom,
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct EffectsFile {
    wallpaper: bool,
    font_smoothing: bool,
    desktop_composition: bool,
    full_window_drag: bool,
    menu_animations: bool,
    themes: bool,
    cursor_shadow: bool,
}

impl Default for EffectsFile {
    fn default() -> Self {
        Effects::FULL.into()
    }
}

impl From<Effects> for EffectsFile {
    fn from(effects: Effects) -> Self {
        let Effects {
            wallpaper,
            font_smoothing,
            desktop_composition,
            full_window_drag,
            menu_animations,
            themes,
            cursor_shadow,
        } = effects;
        Self {
            wallpaper,
            font_smoothing,
            desktop_composition,
            full_window_drag,
            menu_animations,
            themes,
            cursor_shadow,
        }
    }
}

impl From<EffectsFile> for Effects {
    fn from(file: EffectsFile) -> Self {
        let EffectsFile {
            wallpaper,
            font_smoothing,
            desktop_composition,
            full_window_drag,
            menu_animations,
            themes,
            cursor_shadow,
        } = file;
        Self {
            wallpaper,
            font_smoothing,
            desktop_composition,
            full_window_drag,
            menu_animations,
            themes,
            cursor_shadow,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SharedFolderFile {
    name: String,
    path: PathBuf,
}

impl From<&SharedFolder> for SharedFolderFile {
    fn from(folder: &SharedFolder) -> Self {
        let SharedFolder { name, path } = folder;
        Self {
            name: name.clone(),
            path: path.clone(),
        }
    }
}

impl SharedFolderFile {
    /// The folder, unless the name or the path is empty.
    fn into_folder(self) -> Option<SharedFolder> {
        let Self { name, path } = self;
        let name = name.trim().to_owned();
        (!name.is_empty() && !path.as_os_str().is_empty()).then_some(SharedFolder { name, path })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct ReconnectFile {
    enabled: bool,
    minutes: u32,
}

impl Default for ReconnectFile {
    fn default() -> Self {
        Reconnect::default().into()
    }
}

impl From<Reconnect> for ReconnectFile {
    fn from(reconnect: Reconnect) -> Self {
        let Reconnect { enabled, minutes } = reconnect;
        Self { enabled, minutes }
    }
}

impl From<ReconnectFile> for Reconnect {
    fn from(file: ReconnectFile) -> Self {
        let ReconnectFile { enabled, minutes } = file;
        Self {
            enabled,
            // Hand-edited files can hold any number; the form offers only this range.
            minutes: minutes.clamp(1, Reconnect::MAX_MINUTES),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The format a saved connection is written in. A change here breaks existing files.
    const OFFICE: &str = r#"name = "Office PC"
host = "[::1]:3390"
username = 'CORP\jdoe'
sign_in = "password"
monitors = "chosen"
chosen_monitors = [
    "DP-1",
    "HDMI-A-1",
]
fullscreen = true
visual_effects = "custom"
clipboard = true
audio = true
udp = true
microphone = true
microphone_device = "alsa_input.usb-Mic_1234.analog-stereo"
camera = true
shortcuts = "remote"
password_saved = true
stay_signed_in = false
sign_in_saved = false
prevent_lock = true

[reconnect]
enabled = true
minutes = 7

[effects]
wallpaper = false
font_smoothing = true
desktop_composition = true
full_window_drag = false
menu_animations = false
themes = false
cursor_shadow = false

[[shared_folders]]
name = "Documents"
path = "/home/jdoe/Documents"

[[shared_folders]]
name = "Scans"
path = "/mnt/scans"
"#;

    fn office() -> Profile {
        Profile {
            name: "Office PC".into(),
            host: "[::1]:3390".into(),
            username: "CORP\\jdoe".into(),
            monitors: Monitors::Chosen(vec!["DP-1".into(), "HDMI-A-1".into()]),
            fullscreen: true,
            microphone: true,
            microphone_device: DeviceChoice::Device("alsa_input.usb-Mic_1234.analog-stereo".into()),
            camera: true,
            shortcuts: ShortcutMode::Remote,
            visual_effects: VisualEffects::Custom(Effects {
                themes: false,
                ..Effects::BALANCED
            }),
            reconnect: Reconnect {
                enabled: true,
                minutes: 7,
            },
            prevent_lock: true,
            shared_folders: vec![
                SharedFolder {
                    name: "Documents".into(),
                    path: "/home/jdoe/Documents".into(),
                },
                SharedFolder {
                    name: "Scans".into(),
                    path: "/mnt/scans".into(),
                },
            ],
            password_saved: true,
            ..Profile::default()
        }
    }

    #[test]
    fn writes_the_known_format() {
        let text = toml::to_string_pretty(&ProfileFile::from(&office())).unwrap();
        assert_eq!(text, OFFICE);
    }

    #[test]
    fn reads_the_known_format() {
        let file: ProfileFile = toml::from_str(OFFICE).unwrap();
        assert_eq!(Profile::from(file), office());
    }

    #[test]
    fn every_choice_round_trips() {
        for visual_effects in [
            VisualEffects::Automatic,
            VisualEffects::Full,
            VisualEffects::Balanced,
            VisualEffects::Minimal,
            VisualEffects::Custom(Effects::MINIMAL),
        ] {
            let profile = Profile {
                visual_effects,
                ..Profile::default()
            };
            let text = toml::to_string_pretty(&ProfileFile::from(&profile)).unwrap();
            assert_eq!(
                text.contains("[effects]"),
                matches!(visual_effects, VisualEffects::Custom(_))
            );
            let file: ProfileFile = toml::from_str(&text).unwrap();
            assert_eq!(Profile::from(file), profile);
        }
        for monitors in [
            Monitors::Single,
            Monitors::All,
            Monitors::Chosen(vec!["eDP-1".into()]),
        ] {
            let profile = Profile {
                monitors,
                ..Profile::default()
            };
            let text = toml::to_string_pretty(&ProfileFile::from(&profile)).unwrap();
            let file: ProfileFile = toml::from_str(&text).unwrap();
            assert_eq!(Profile::from(file), profile);
        }
    }

    #[test]
    fn udp_setting_round_trips() {
        for udp in [true, false] {
            let profile = Profile {
                udp,
                ..Profile::default()
            };
            let text = toml::to_string_pretty(&ProfileFile::from(&profile)).unwrap();
            assert!(text.contains(&format!("udp = {udp}")));
            let file: ProfileFile = toml::from_str(&text).unwrap();
            assert_eq!(Profile::from(file), profile);
        }
    }

    #[test]
    fn missing_keys_take_their_defaults() {
        let file: ProfileFile = toml::from_str(
            "visual_effects = \"custom\"\n[effects]\nwallpaper = false\n[reconnect]\nenabled = false\n",
        )
        .unwrap();
        let profile = Profile::from(file);
        assert_eq!(
            profile.visual_effects,
            VisualEffects::Custom(Effects {
                wallpaper: false,
                ..Effects::FULL
            })
        );
        assert_eq!(
            profile.reconnect,
            Reconnect {
                enabled: false,
                minutes: Reconnect::default().minutes,
            }
        );
        let empty: ProfileFile = toml::from_str("").unwrap();
        assert_eq!(
            Profile::from(empty).visual_effects,
            VisualEffects::Automatic
        );
        assert!(Profile::from(toml::from_str::<ProfileFile>("").unwrap()).udp);
    }

    #[test]
    fn hand_edited_values_read_as_the_form_writes_them() {
        let read = |text: &str| Profile::from(toml::from_str::<ProfileFile>(text).unwrap());
        let profile = read(
            "name = \"  \"\nhost = \" pc.example \"\nusername = \" jdoe \"\n\
             [reconnect]\nminutes = 500\n",
        );
        assert_eq!(
            (profile.name.as_str(), profile.host.as_str()),
            ("pc.example", "pc.example")
        );
        assert_eq!(profile.username, "jdoe");
        assert_eq!(profile.reconnect.minutes, Reconnect::MAX_MINUTES);
        assert_eq!(read("[reconnect]\nminutes = 0\n").reconnect.minutes, 1);
        assert_eq!(
            read("monitors = \"chosen\"\nchosen_monitors = [\" \", \"DP-1\", \"DP-1\"]\n").monitors,
            Monitors::Chosen(vec!["DP-1".into()])
        );
        assert_eq!(read("monitors = \"chosen\"\n").monitors, Monitors::Single);
    }

    #[test]
    fn incomplete_shared_folders_are_dropped_not_fatal() {
        let file: ProfileFile = toml::from_str(
            "[[shared_folders]]\npath = \"/srv\"\n\n\
             [[shared_folders]]\nname = \"Nowhere\"\n\n\
             [[shared_folders]]\nname = \" Scans \"\npath = \"/mnt/scans\"\n",
        )
        .unwrap();
        assert_eq!(
            Profile::from(file).shared_folders,
            [SharedFolder {
                name: "Scans".into(),
                path: "/mnt/scans".into(),
            }]
        );
    }
}

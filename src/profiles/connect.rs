//! Turning a profile into what the session engine connects with.

use super::{Profile, SignIn};
use crate::capture::{DeviceKind, PerKind};
use crate::session::{
    Authentication, ConnectParams, DEFAULT_RDP_PORT, MonitorSpec, Password, entra_computer_name,
};

/// The desktop the session windows ask for at connect time, in physical pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialDisplay {
    pub desktop_size: (u16, u16),
    /// Desktop scale in percent.
    pub scale_factor: u32,
    /// Monitors to advertise; `None` for a single window.
    pub monitors: Option<Vec<MonitorSpec>>,
}

impl Profile {
    /// What to connect with: this profile, `password`, the display the windows will show, and the
    /// local keyboard layout (its XKB description, [`ConnectParams::keyboard_layout`]).
    ///
    /// The host is parsed as [`parse_endpoint`] does, and `DOMAIN\user` is split into domain and
    /// user. `password` is used only with [`SignIn::Password`]. With [`SignIn::LoginScreen`] no
    /// credentials are sent at all: user name and domain are left empty too. With
    /// [`SignIn::Entra`] no sign-in is kept; the caller sets one in [`Authentication::Entra`].
    ///
    /// # Errors
    ///
    /// The message to show when the host is missing or malformed, or is an IP address with
    /// [`SignIn::Entra`].
    pub fn connect_params(
        &self,
        password: Password,
        display: &InitialDisplay,
        graphics_pipeline: bool,
        keyboard_layout: Option<String>,
    ) -> Result<ConnectParams, &'static str> {
        let (host, port) = parse_endpoint(&self.host)?;
        if self.sign_in == SignIn::Entra && entra_computer_name(&host).is_none() {
            return Err(
                "Microsoft Entra ID sign-in needs the computer's name as the host, not its IP address",
            );
        }
        let (domain, username) = if self.sign_in.uses_username() {
            split_domain(&self.username)
        } else {
            (None, String::new())
        };
        let authentication = match self.sign_in {
            SignIn::Password => Authentication::Password(password),
            SignIn::LoginScreen => Authentication::LoginScreen,
            SignIn::Entra => Authentication::Entra {
                refresh_token: None,
                keep: false,
            },
        };
        Ok(ConnectParams {
            host,
            port,
            username,
            domain,
            authentication,
            desktop_size: display.desktop_size,
            scale_factor: display.scale_factor,
            clipboard: self.clipboard,
            audio: self.audio,
            udp: self.udp,
            capture: PerKind::new(|kind| match kind {
                DeviceKind::Microphone => self.microphone.then(|| self.microphone_device.clone()),
                DeviceKind::Camera => self.camera.then(|| self.camera_device.clone()),
            }),
            monitors: display.monitors.clone(),
            visual_effects: self.visual_effects,
            reconnect: self.reconnect,
            graphics_pipeline,
            prevent_lock: self.prevent_lock,
            shared_folders: self.shared_folders.clone(),
            keyboard_layout,
        })
    }
}

/// Splits `DOMAIN\user` into the domain and the user name. `user@domain` (a UPN) is passed on
/// whole, which CredSSP understands, and `.\user` means a local account (no domain).
fn split_domain(username: &str) -> (Option<String>, String) {
    match username.split_once('\\') {
        Some((domain, user)) if !domain.is_empty() && domain != "." => {
            (Some(domain.to_owned()), user.to_owned())
        }
        Some((_, user)) => (None, user.to_owned()),
        None => (None, username.to_owned()),
    }
}

/// Parses `host`, `host:port`, `[ipv6]` or `[ipv6]:port`; the port defaults to [`DEFAULT_RDP_PORT`].
///
/// # Errors
///
/// The message to show when the host is missing or malformed.
pub fn parse_endpoint(input: &str) -> Result<(String, u16), &'static str> {
    let input = input.trim();
    if let Some(bracketed) = input.strip_prefix('[') {
        let (address, rest) = bracketed
            .split_once(']')
            .ok_or("Missing ] in IPv6 address")?;
        let port = match rest.strip_prefix(':') {
            Some(port) => port.parse().map_err(|_| INVALID_PORT)?,
            None if rest.is_empty() => DEFAULT_RDP_PORT,
            None => return Err("Unexpected text after IPv6 address"),
        };
        return endpoint(address, port);
    }
    // More than one colon without brackets is a bare IPv6 address.
    match input.split_once(':') {
        Some((host, port)) if !port.contains(':') => {
            endpoint(host, port.parse().map_err(|_| INVALID_PORT)?)
        }
        _ => endpoint(input, DEFAULT_RDP_PORT),
    }
}

const INVALID_PORT: &str = "Invalid port";

/// Checks a parsed host and port.
fn endpoint(host: &str, port: u16) -> Result<(String, u16), &'static str> {
    if host.is_empty() {
        Err("Enter a host to connect to")
    } else if host.contains(char::is_whitespace) {
        Err("Host names can't contain spaces")
    } else if port == 0 {
        Err(INVALID_PORT)
    } else {
        Ok((host.to_owned(), port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Reconnect, VisualEffects};

    fn display() -> InitialDisplay {
        InitialDisplay {
            desktop_size: (2560, 800),
            scale_factor: 125,
            monitors: Some(vec![MonitorSpec {
                x: 0,
                y: 0,
                width: 2560,
                height: 800,
                scale: 125,
            }]),
        }
    }

    fn profile() -> Profile {
        Profile {
            host: "[fe80::1]:3390".into(),
            username: "CORP\\jdoe".into(),
            clipboard: false,
            visual_effects: VisualEffects::Minimal,
            reconnect: Reconnect {
                enabled: false,
                minutes: 3,
            },
            ..Profile::default()
        }
    }

    #[test]
    fn carries_the_profile_and_display() {
        let params = profile()
            .connect_params(
                Password("secret".into()),
                &display(),
                true,
                Some("German".into()),
            )
            .unwrap();
        assert_eq!((params.host.as_str(), params.port), ("fe80::1", 3390));
        assert_eq!(params.domain.as_deref(), Some("CORP"));
        assert_eq!(params.username, "jdoe");
        assert_eq!(
            params.authentication,
            Authentication::Password(Password("secret".into()))
        );
        assert_eq!(params.desktop_size, (2560, 800));
        assert_eq!(params.scale_factor, 125);
        assert_eq!(params.monitors, display().monitors);
        assert!(!params.clipboard && params.audio);
        assert_eq!(params.visual_effects, profile().visual_effects);
        assert_eq!(params.reconnect, profile().reconnect);
        assert!(params.graphics_pipeline);
        assert!(params.udp);
        assert_eq!(params.keyboard_layout.as_deref(), Some("German"));
        let no_udp = Profile {
            udp: false,
            ..profile()
        };
        assert!(
            !no_udp
                .connect_params(Password("secret".into()), &display(), true, None)
                .unwrap()
                .udp
        );
    }

    #[test]
    fn login_screen_sends_no_credentials() {
        let mut profile = profile();
        profile.sign_in = SignIn::LoginScreen;
        let params = profile
            .connect_params(Password("secret".into()), &display(), false, None)
            .unwrap();
        assert_eq!(params.authentication, Authentication::LoginScreen);
        assert_eq!(params.username, "");
        assert_eq!(params.domain, None);
        assert!(!params.graphics_pipeline);
    }

    #[test]
    fn entra_keeps_the_user_name_and_drops_the_password() {
        let mut profile = profile();
        profile.sign_in = SignIn::Entra;
        profile.host = "pc-42.corp.example".into();
        profile.username = "AzureAD\\jdoe@corp.example".into();
        let params = profile
            .connect_params(Password("secret".into()), &display(), true, None)
            .unwrap();
        assert_eq!(
            params.authentication,
            Authentication::Entra {
                refresh_token: None,
                keep: false,
            }
        );
        assert_eq!(params.username, "jdoe@corp.example");
    }

    #[test]
    fn entra_needs_a_computer_name() {
        let mut profile = profile();
        profile.sign_in = SignIn::Entra;
        profile.host = "10.0.0.5".into();
        let error = profile
            .connect_params(Password::default(), &display(), true, None)
            .unwrap_err();
        assert!(error.contains("not its IP address"), "{error}");
    }

    #[test]
    fn a_bad_host_is_reported() {
        let mut profile = profile();
        profile.host = "host:0".into();
        assert_eq!(
            profile
                .connect_params(Password::default(), &display(), true, None)
                .unwrap_err(),
            "Invalid port"
        );
    }

    #[test]
    fn splits_domains() {
        assert_eq!(
            split_domain("CORP\\jdoe"),
            (Some("CORP".into()), "jdoe".into())
        );
        assert_eq!(
            split_domain("jdoe@corp.example"),
            (None, "jdoe@corp.example".into())
        );
        assert_eq!(split_domain(".\\admin"), (None, "admin".into()));
        assert_eq!(split_domain("Tester"), (None, "Tester".into()));
    }

    #[test]
    fn parses_endpoints() {
        assert_eq!(
            parse_endpoint(" example.com "),
            Ok(("example.com".into(), 3389))
        );
        assert_eq!(
            parse_endpoint("10.0.0.1:3390"),
            Ok(("10.0.0.1".into(), 3390))
        );
        assert_eq!(parse_endpoint("[::1]:4000"), Ok(("::1".into(), 4000)));
        assert_eq!(parse_endpoint("[fe80::1]"), Ok(("fe80::1".into(), 3389)));
        assert_eq!(parse_endpoint("fe80::1"), Ok(("fe80::1".into(), 3389)));
    }

    #[test]
    fn rejects_bad_endpoints() {
        assert!(parse_endpoint("").is_err());
        assert!(parse_endpoint("host:").is_err());
        assert_eq!(
            parse_endpoint("Test VM"),
            Err("Host names can't contain spaces")
        );
        assert!(parse_endpoint("host:99999").is_err());
        assert!(parse_endpoint("host:0").is_err());
        assert!(parse_endpoint("[::1").is_err());
        assert!(parse_endpoint(":3389").is_err());
    }
}

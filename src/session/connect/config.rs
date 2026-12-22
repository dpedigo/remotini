//! The connector configuration: what this client announces (name, visual effects, link type,
//! monitors, codecs, time zone).

use ironrdp::connector::{AudioPlaybackMode, BitmapConfig, Credentials, DesktopSize};
use ironrdp::pdu::gcc::{
    ClientClusterData, ConnectionType, MultiTransportFlags, RdpVersion, RedirectionFlags,
    RedirectionVersion,
};
use ironrdp::pdu::rdp::capability_sets::{
    MajorPlatformType, RailSupportLevel, client_codecs_capabilities,
};
use ironrdp::pdu::rdp::client_info::{CompressionType, PerformanceFlags};

use super::keyboard::Keyboard;
use super::timezone::TimeZone;
use crate::session::layout::{self, MonitorPlan};
use crate::session::{Authentication, ConnectParams, Effects, VisualEffects};

/// The RDP client name is limited to 15 characters.
const CLIENT_NAME_MAX: usize = 15;

/// The monitor layout to advertise: `None` (single monitor of `desktop_size`) when none was asked for or
/// it cannot be expressed.
pub(super) fn initial_plan(params: &ConnectParams) -> Option<MonitorPlan> {
    let specs = params
        .monitors
        .as_deref()
        .filter(|specs| !specs.is_empty())?;
    match layout::plan(specs) {
        Ok(plan) => {
            tracing::info!(
                monitors = plan.rects().len(),
                desktop = ?plan.desktop(),
                "advertising a multi-monitor layout"
            );
            Some(plan)
        }
        Err(error) => {
            tracing::warn!(%error, "unusable monitor layout; connecting with a single monitor");
            None
        }
    }
}

/// The multitransport flags announced: reliable UDP, with the Soft-Sync handover from TCP.
pub(super) fn reliable_udp_multitransport_flags(enabled: bool) -> Option<MultiTransportFlags> {
    enabled.then_some(
        MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
    )
}

/// GCC Client Cluster Data, as mstsc sends it. Redirection version 6 implies multitransport support;
/// without UDP version 5 is advertised.
pub(super) fn client_cluster_data(udp: bool) -> ClientClusterData {
    ClientClusterData {
        flags: RedirectionFlags::REDIRECTION_SUPPORTED,
        redirection_version: if udp {
            RedirectionVersion::V6
        } else {
            RedirectionVersion::V5
        },
        redirected_session_id: 0,
    }
}

pub(super) fn client_name() -> String {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name: String = hostname
        .trim()
        .chars()
        .filter(char::is_ascii_graphic)
        .take(CLIENT_NAME_MAX)
        .collect();
    if name.is_empty() {
        "remotini".to_owned()
    } else {
        name
    }
}

/// The link type reported to the server. Auto-detect hands the choice of effects to the server;
/// any fixed type makes it apply the client's effects. For those, the type only describes the
/// choice (Windows logs it), so each preset reports the link it suits.
fn connection_type(visual_effects: VisualEffects) -> ConnectionType {
    match visual_effects {
        VisualEffects::Automatic => ConnectionType::Autodetect,
        VisualEffects::Full | VisualEffects::Custom(_) => ConnectionType::Lan,
        VisualEffects::Balanced => ConnectionType::BroadbandHigh,
        VisualEffects::Minimal => ConnectionType::Modem,
    }
}

/// The Client Info performance flags that disable (or enable) each visual effect.
fn performance_flags(effects: &Effects) -> PerformanceFlags {
    let mut flags = PerformanceFlags::empty();
    flags.set(PerformanceFlags::DISABLE_WALLPAPER, !effects.wallpaper);
    flags.set(
        PerformanceFlags::DISABLE_FULLWINDOWDRAG,
        !effects.full_window_drag,
    );
    flags.set(
        PerformanceFlags::DISABLE_MENUANIMATIONS,
        !effects.menu_animations,
    );
    flags.set(PerformanceFlags::DISABLE_THEMING, !effects.themes);
    flags.set(
        PerformanceFlags::DISABLE_CURSOR_SHADOW,
        !effects.cursor_shadow,
    );
    flags.set(
        PerformanceFlags::ENABLE_FONT_SMOOTHING,
        effects.font_smoothing,
    );
    flags.set(
        PerformanceFlags::ENABLE_DESKTOP_COMPOSITION,
        effects.desktop_composition,
    );
    flags
}

#[expect(
    deprecated,
    reason = "a `Config` literal must name every field, including the deprecated one"
)]
pub(super) fn build_config(
    params: &ConnectParams,
    plan: Option<&MonitorPlan>,
    audio: bool,
    microphone: bool,
) -> ironrdp::connector::Config {
    let with_password = matches!(params.authentication, Authentication::Password(_));
    let (username, password, domain) = match &params.authentication {
        Authentication::Password(password) => (
            params.username.clone(),
            password.0.clone(),
            params.domain.clone(),
        ),
        Authentication::LoginScreen => (String::new(), String::new(), None),
        // The token signs in; the user name only goes into the Client Info.
        Authentication::Entra { .. } => (
            params.username.clone(),
            String::new(),
            params.domain.clone(),
        ),
    };
    // 100..=500 percent counts as a real scale factor; anything else means "unspecified".
    let scale_factor = plan.map_or(params.scale_factor, MonitorPlan::scale);
    let desktop_scale_factor = if (100..=500).contains(&scale_factor) {
        scale_factor
    } else {
        0
    };
    let desktop_size = plan.map_or(params.desktop_size, |plan| {
        let (width, height) = plan.desktop();
        // INVARIANT: a plan's desktop is at most 32766 in each dimension.
        (
            layout::saturating_u16(width),
            layout::saturating_u16(height),
        )
    });
    let keyboard = Keyboard::for_layout_name(params.keyboard_layout.as_deref());
    let time_zone = TimeZone::local();
    let bitmap = client_codecs_capabilities(&[])
        .ok()
        .map(|codecs| BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs,
            // Off: classic graphics gets bitmaps.
            drawing_orders: false,
        });

    ironrdp::connector::Config {
        credentials: Credentials::UsernamePassword { username, password },
        domain,
        // Password: NLA (CredSSP over TLS). Login screen: TLS only. Entra: the connector's
        // `with_entra_auth` asks for RDS AAD only, whatever these say.
        enable_tls: true,
        enable_credssp: with_password,
        enable_standard_rdp_security: false,
        keyboard_type: keyboard.kind,
        keyboard_subtype: keyboard.subtype,
        keyboard_layout: keyboard.layout,
        keyboard_functional_keys_count: 12,
        // IronRDP always sets VALID_CONNECTION_TYPE and SUPPORT_NET_CHAR_AUTODETECT in the early
        // capability flags, and answers the server's measurements, so auto-detect needs nothing else.
        connection_type: connection_type(params.visual_effects),
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize {
            width: desktop_size.0,
            height: desktop_size.1,
        },
        monitor_layout: plan.map(MonitorPlan::client_monitor_data),
        bitmap,
        client_build: 0,
        client_name: client_name(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: MajorPlatformType::UNIX,
        enable_server_pointer: true,
        request_data: None,
        autologon: with_password,
        enable_audio_playback: false,
        // INFO_AUDIOCAPTURE: the server may open AUDIO_INPUT.
        enable_audio_capture: microphone,
        // Only with the RDPAUDIO_* endpoint channels registered, which Remotini doesn't.
        redirect_multiple_audio_devices: false,
        audio_playback_mode: Some(if audio {
            AudioPlaybackMode::Client
        } else {
            AudioPlaybackMode::Disabled
        }),
        compression_type: Some(CompressionType::Rdp61),
        pointer_software_rendering: false,
        multitransport_flags: reliable_udp_multitransport_flags(params.udp),
        // Only with the graphics pipeline channel registered above, or the desktop stays blank.
        support_dyn_vc_gfx_protocol: params.graphics_pipeline,
        rdp_version: RdpVersion::V5_PLUS,
        performance_flags: performance_flags(&params.visual_effects.effects()),
        desktop_scale_factor,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        hardware_id: None,
        license_cache: None,
        timezone_info: time_zone.info,
        dynamic_time_zone: time_zone.dynamic,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_disables_nothing() {
        let flags = performance_flags(&Effects::FULL);
        assert_eq!(
            flags,
            PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION
        );
    }

    #[test]
    fn minimal_disables_everything() {
        let flags = performance_flags(&Effects::MINIMAL);
        assert_eq!(
            flags,
            PerformanceFlags::DISABLE_WALLPAPER
                | PerformanceFlags::DISABLE_FULLWINDOWDRAG
                | PerformanceFlags::DISABLE_MENUANIMATIONS
                | PerformanceFlags::DISABLE_THEMING
                | PerformanceFlags::DISABLE_CURSOR_SHADOW
        );
    }

    #[test]
    fn each_switch_maps_to_its_own_flag() {
        let all_off = Effects::MINIMAL;
        let flags = performance_flags(&all_off);
        assert_eq!(flags.bits().count_ones(), 5);
        let only_wallpaper = Effects {
            wallpaper: true,
            ..all_off
        };
        assert!(!performance_flags(&only_wallpaper).contains(PerformanceFlags::DISABLE_WALLPAPER));
        let only_smoothing = Effects {
            font_smoothing: true,
            ..all_off
        };
        assert!(
            performance_flags(&only_smoothing).contains(PerformanceFlags::ENABLE_FONT_SMOOTHING)
        );
    }

    #[test]
    fn udp_announces_reliable_udp_and_soft_sync() {
        assert_eq!(reliable_udp_multitransport_flags(false), None);
        let flags = reliable_udp_multitransport_flags(true).unwrap();
        assert!(flags.contains(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
        assert!(flags.contains(MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP));
    }

    #[test]
    fn cluster_data_advertises_multitransport_only_with_udp() {
        let with_udp = client_cluster_data(true);
        assert_eq!(with_udp.redirection_version, RedirectionVersion::V6);
        assert_eq!(with_udp.flags, RedirectionFlags::REDIRECTION_SUPPORTED);
        assert_eq!(with_udp.redirected_session_id, 0);
        let without_udp = client_cluster_data(false);
        assert_eq!(without_udp.redirection_version, RedirectionVersion::V5);
    }

    #[test]
    fn only_automatic_reports_auto_detect() {
        assert_eq!(
            connection_type(VisualEffects::Automatic),
            ConnectionType::Autodetect
        );
        for fixed in [
            VisualEffects::Full,
            VisualEffects::Balanced,
            VisualEffects::Minimal,
            VisualEffects::Custom(Effects::MINIMAL),
        ] {
            assert_ne!(connection_type(fixed), ConnectionType::Autodetect);
        }
    }
}

#[cfg(any(target_os = "linux", test))]
use gitcomet_base::platform::detect_is_wsl;
#[cfg(target_os = "linux")]
use gitcomet_base::platform::read_linux_osrelease;
use gpui::Decorations;
use std::sync::OnceLock;

const WINDOW_FRAME_ENV: &str = "GITCOMET_WINDOW_FRAME";
const HYPRLAND_ENV: &str = "HYPRLAND_INSTANCE_SIGNATURE";
const SWAY_ENV: &str = "SWAYSOCK";
const NIRI_ENV: &str = "NIRI_SOCKET";
const RIVER_ENV: &str = "RIVER";
const XDG_CURRENT_DESKTOP_ENV: &str = "XDG_CURRENT_DESKTOP";

/// Who draws the frame around a window -- its outline and rounded corners. The
/// app's own title bar, tabs and controls stay either way.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowFrameMode {
    /// The compositor on a tiling compositor (Hyprland, Sway), which borders
    /// and rounds every window itself; the app everywhere else.
    #[default]
    Auto,
    /// The app outlines and rounds every edge and corner the compositor has
    /// not tiled.
    App,
    /// The compositor: the app draws neither outline nor rounding.
    Compositor,
}

impl WindowFrameMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::App, Self::Compositor];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::App => "app",
            Self::Compositor => "compositor",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| key.trim().eq_ignore_ascii_case(mode.key()))
    }

    /// Whether the compositor frames the window, given whether it tiles.
    pub const fn compositor_frames(self, tiling_wm: bool) -> bool {
        match self {
            Self::Auto => tiling_wm,
            Self::App => false,
            Self::Compositor => true,
        }
    }
}

/// Only the live app reads the session's compositor; tests and benchmarks run
/// on a plain desktop wherever they run.
fn reads_session_desktop() -> bool {
    cfg!(any(target_os = "linux", target_os = "freebsd"))
        && crate::ui_runtime::current().mode() == crate::ui_runtime::UiRuntimeMode::Live
}

fn tiling_wm_from_sources(
    hyprland: Option<&std::ffi::OsStr>,
    sway: Option<&std::ffi::OsStr>,
    niri: Option<&std::ffi::OsStr>,
    river: Option<&std::ffi::OsStr>,
    xdg_current_desktop: Option<&std::ffi::OsStr>,
) -> bool {
    let has_env = [hyprland, sway, niri, river]
        .into_iter()
        .any(|value| value.is_some_and(|value| !value.is_empty()));
    if has_env {
        return true;
    }
    xdg_current_desktop
        .and_then(|value| value.to_str())
        .is_some_and(|desktop| {
            desktop
                .split(':')
                .any(|t| matches!(t.trim().to_ascii_lowercase().as_str(), "niri" | "river"))
        })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LinuxGuiEnvironment {
    pub is_wsl: bool,
    pub has_x11: bool,
    pub has_wayland: bool,
    pub has_xdg_runtime_dir: bool,
}

impl LinuxGuiEnvironment {
    #[cfg(target_os = "linux")]
    pub fn detect() -> Self {
        let osrelease = read_linux_osrelease();
        Self::from_sources(
            detect_is_wsl(
                env_has_non_empty_os(std::env::var_os("WSL_DISTRO_NAME").as_deref()),
                env_has_non_empty_os(std::env::var_os("WSL_INTEROP").as_deref()),
                osrelease.as_deref(),
            ),
            env_has_non_empty_os(std::env::var_os("DISPLAY").as_deref()),
            env_has_non_empty_os(std::env::var_os("WAYLAND_DISPLAY").as_deref()),
            env_has_non_empty_os(std::env::var_os("XDG_RUNTIME_DIR").as_deref()),
        )
    }

    #[cfg(any(target_os = "linux", test))]
    fn from_sources(
        is_wsl: bool,
        has_x11: bool,
        has_wayland: bool,
        has_xdg_runtime_dir: bool,
    ) -> Self {
        Self {
            is_wsl,
            has_x11,
            has_wayland,
            has_xdg_runtime_dir,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn session_is_gui_capable(&self) -> bool {
        self.has_x11 || (self.has_wayland && self.has_xdg_runtime_dir)
    }

    pub fn should_render_custom_window_chrome(decorations: Decorations) -> bool {
        let _ = decorations;
        true
    }

    pub fn should_suppress_custom_window_frame(decorations: Decorations) -> bool {
        !Self::should_render_custom_window_chrome(decorations)
    }

    /// Whether the session runs a tiling compositor that borders, rounds,
    /// moves and closes windows itself: Hyprland, Sway, Niri, or River.
    pub fn is_tiling_wm() -> bool {
        static TILING_WM: OnceLock<bool> = OnceLock::new();
        reads_session_desktop()
            && *TILING_WM.get_or_init(|| {
                tiling_wm_from_sources(
                    std::env::var_os(HYPRLAND_ENV).as_deref(),
                    std::env::var_os(SWAY_ENV).as_deref(),
                    std::env::var_os(NIRI_ENV).as_deref(),
                    std::env::var_os(RIVER_ENV).as_deref(),
                    std::env::var_os(XDG_CURRENT_DESKTOP_ENV).as_deref(),
                )
            })
    }

    /// This session's frame mode: `GITCOMET_WINDOW_FRAME` (`auto`, `app` or
    /// `compositor`), else [`WindowFrameMode::Auto`].
    pub fn window_frame_mode() -> WindowFrameMode {
        static MODE: OnceLock<WindowFrameMode> = OnceLock::new();
        if !reads_session_desktop() {
            return WindowFrameMode::Auto;
        }
        *MODE.get_or_init(|| {
            std::env::var(WINDOW_FRAME_ENV)
                .ok()
                .and_then(|key| WindowFrameMode::from_key(&key))
                .unwrap_or_default()
        })
    }

    /// Whether the compositor, not the app, frames this session's windows.
    pub fn compositor_draws_window_frame() -> bool {
        Self::window_frame_mode().compositor_frames(Self::is_tiling_wm())
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn launch_failure_message(&self) -> String {
        let name = gitcomet_base::identity::current().display_name();
        if self.is_wsl {
            if self.has_wayland && !self.has_xdg_runtime_dir && !self.has_x11 {
                return format!(
                    "WAYLAND_DISPLAY is set in this WSL environment, but XDG_RUNTIME_DIR is missing. Start {name} from a WSLg-enabled terminal or ensure the WSLg session variables are exported."
                );
            }
            return format!(
                "No GUI session detected in this WSL environment. {name} requires WSLg with WAYLAND_DISPLAY or DISPLAY set to open windows."
            );
        }

        if self.has_wayland && !self.has_xdg_runtime_dir && !self.has_x11 {
            return format!(
                "WAYLAND_DISPLAY is set, but XDG_RUNTIME_DIR is missing. Launch {name} from an active desktop session."
            );
        }

        format!(
            "No GUI session detected. {name} requires an X11 or Wayland session to open windows. Launch it from an active desktop session."
        )
    }
}

#[cfg(target_os = "linux")]
fn env_has_non_empty_os(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Tiling;

    #[test]
    fn detect_is_wsl_prefers_explicit_wsl_environment_variables() {
        assert!(detect_is_wsl(true, false, None));
        assert!(detect_is_wsl(false, true, None));
    }

    #[test]
    fn detect_is_wsl_falls_back_to_linux_osrelease() {
        assert!(detect_is_wsl(
            false,
            false,
            Some("6.6.87.2-microsoft-standard-WSL2")
        ));
        assert!(!detect_is_wsl(false, false, Some("6.8.0-generic")));
    }

    #[test]
    fn session_is_gui_capable_accepts_x11_without_xdg_runtime_dir() {
        let env = LinuxGuiEnvironment::from_sources(false, true, false, false);
        assert!(env.session_is_gui_capable());
    }

    #[test]
    fn session_is_gui_capable_requires_xdg_runtime_dir_for_wayland_only_sessions() {
        let env = LinuxGuiEnvironment::from_sources(false, false, true, false);
        assert!(!env.session_is_gui_capable());
    }

    #[test]
    fn suppresses_custom_window_frame_for_server_decorations() {
        assert!(!LinuxGuiEnvironment::should_suppress_custom_window_frame(
            Decorations::Server
        ));
        assert!(!LinuxGuiEnvironment::should_suppress_custom_window_frame(
            Decorations::Client {
                tiling: Tiling::default(),
            }
        ));
    }

    #[test]
    fn custom_window_chrome_is_kept_for_server_decorations() {
        assert!(LinuxGuiEnvironment::should_render_custom_window_chrome(
            Decorations::Server
        ));
        assert!(LinuxGuiEnvironment::should_render_custom_window_chrome(
            Decorations::Client {
                tiling: Tiling::default(),
            }
        ));
    }

    #[test]
    fn hyprland_sway_niri_and_river_are_tiling_compositors() {
        let set = Some(std::ffi::OsStr::new("a1b2c3_1764374400_123456"));
        let empty = Some(std::ffi::OsStr::new(""));
        assert!(
            tiling_wm_from_sources(set, None, None, None, None),
            "Hyprland"
        );
        assert!(
            tiling_wm_from_sources(
                None,
                Some(std::ffi::OsStr::new("/run/user/1000/sway-ipc.sock")),
                None,
                None,
                None,
            ),
            "Sway"
        );
        assert!(
            tiling_wm_from_sources(
                None,
                None,
                Some(std::ffi::OsStr::new("/run/user/1000/niri.wayland-1.sock")),
                None,
                None,
            ),
            "Niri via NIRI_SOCKET"
        );
        assert!(
            tiling_wm_from_sources(None, None, None, Some(std::ffi::OsStr::new("1")), None,),
            "River via RIVER"
        );
        assert!(
            tiling_wm_from_sources(
                None,
                None,
                None,
                None,
                Some(std::ffi::OsStr::new("wlroots:Niri")),
            ),
            "Niri via XDG_CURRENT_DESKTOP"
        );
        assert!(
            tiling_wm_from_sources(None, None, None, None, Some(std::ffi::OsStr::new("river")),),
            "River via XDG_CURRENT_DESKTOP"
        );
        assert!(
            !tiling_wm_from_sources(
                None,
                None,
                None,
                None,
                Some(std::ffi::OsStr::new("X-Driver")),
            ),
            "substring match like X-Driver must not false-positive as river"
        );
        assert!(
            !tiling_wm_from_sources(
                None,
                None,
                None,
                None,
                Some(std::ffi::OsStr::new("wlroots:X-Driver:miniri")),
            ),
            "non-exact colon-delimited tokens must not match niri or river"
        );
        assert!(
            !tiling_wm_from_sources(None, None, None, None, Some(std::ffi::OsStr::new("GNOME")),),
            "GNOME is a floating desktop"
        );
        assert!(
            !tiling_wm_from_sources(None, None, None, None, None),
            "a floating desktop"
        );
        assert!(
            !tiling_wm_from_sources(empty, empty, empty, empty, empty),
            "an exported but empty variable names no compositor"
        );
    }

    #[test]
    fn auto_frame_mode_leaves_the_frame_to_a_tiling_compositor() {
        assert!(WindowFrameMode::Auto.compositor_frames(true));
        assert!(!WindowFrameMode::Auto.compositor_frames(false));
        assert!(!WindowFrameMode::App.compositor_frames(true));
        assert!(WindowFrameMode::Compositor.compositor_frames(false));
        assert_eq!(WindowFrameMode::default(), WindowFrameMode::Auto);
    }

    #[test]
    fn window_frame_mode_keys_round_trip_and_tolerate_case() {
        for mode in WindowFrameMode::ALL {
            assert_eq!(WindowFrameMode::from_key(mode.key()), Some(mode));
        }
        assert_eq!(
            WindowFrameMode::from_key(" Compositor\n"),
            Some(WindowFrameMode::Compositor)
        );
        assert_eq!(WindowFrameMode::from_key("server"), None);
    }

    /// The live app reads the session; everything else must not, or a test
    /// run under Hyprland would lose its window controls and frame.
    #[test]
    fn only_the_live_app_reads_the_session_desktop() {
        assert!(!LinuxGuiEnvironment::is_tiling_wm());
        assert_eq!(
            LinuxGuiEnvironment::window_frame_mode(),
            WindowFrameMode::Auto
        );
        assert!(!LinuxGuiEnvironment::compositor_draws_window_frame());
    }

    #[test]
    fn launch_failure_message_mentions_wslg_for_wsl_sessions_without_display() {
        let env = LinuxGuiEnvironment::from_sources(true, false, false, false);
        let message = env.launch_failure_message();
        assert!(message.contains("WSLg"));
        assert!(message.contains("WAYLAND_DISPLAY"));
    }

    #[test]
    fn launch_failure_message_mentions_xdg_runtime_for_wayland_only_sessions() {
        let env = LinuxGuiEnvironment::from_sources(false, false, true, false);
        let message = env.launch_failure_message();
        assert!(message.contains("XDG_RUNTIME_DIR"));
    }
}

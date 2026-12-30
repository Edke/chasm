//! Fonts and shortcuts shared by the editor and its host.
#[macro_export]
macro_rules! secondary {
    ($keys:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $keys)
        } else {
            concat!("ctrl-", $keys)
        }
    };
}
#[macro_export]
macro_rules! by_platform {
    ($macos:expr, $other:expr) => {
        if cfg!(target_os = "macos") {
            $macos
        } else {
            $other
        }
    };
}
#[cfg(not(any(target_os = "macos", windows)))]
static MONO_FAMILY: std::sync::OnceLock<gpui::SharedString> = std::sync::OnceLock::new();
#[cfg(not(any(target_os = "macos", windows)))]
static UI_FAMILY: std::sync::OnceLock<gpui::SharedString> = std::sync::OnceLock::new();

/// Resolves the platform font families in the background so the first frame
/// doesn't block on `fc-match`.
pub fn prewarm() {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("chasm-fontconfig".into())
                .spawn(|| {
                    let _ = mono();
                    let _ = ui_font();
                });
        });
    }
}

/// The platform's monospaced family: fontconfig's `monospace` on Linux.
pub fn mono() -> gpui::SharedString {
    #[cfg(target_os = "macos")]
    {
        "Menlo".into()
    }
    #[cfg(windows)]
    {
        "Consolas".into()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        MONO_FAMILY
            .get_or_init(|| fc_match("monospace", "DejaVu Sans Mono"))
            .clone()
    }
}

/// The platform's UI family: fontconfig's `sans-serif` on Linux.
pub fn ui_font() -> gpui::SharedString {
    #[cfg(target_os = "macos")]
    {
        ".SystemUIFont".into()
    }
    #[cfg(windows)]
    {
        "Segoe UI".into()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        UI_FAMILY
            .get_or_init(|| fc_match("sans-serif", "DejaVu Sans"))
            .clone()
    }
}

/// The family fontconfig resolves `pattern` to, or `fallback` without
/// fontconfig.
#[cfg(not(any(target_os = "macos", windows)))]
fn fc_match(pattern: &str, fallback: &'static str) -> gpui::SharedString {
    std::process::Command::new("fc-match")
        .args(["--format=%{family[0]}", pattern])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|family| family.trim().to_owned())
        .filter(|family| !family.is_empty())
        .map_or_else(|| fallback.into(), Into::into)
}

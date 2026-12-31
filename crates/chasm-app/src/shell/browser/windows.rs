//! Windows has no embedded browser host.
use super::*;

pub(super) struct Host;

pub(super) fn address(_: &str) -> Option<std::ffi::CString> {
    None
}

impl Host {
    pub fn new(_: &mut Window, _: &mut Context<Browser>) -> Rc<Self> {
        Rc::new(Self)
    }
    pub fn keep_in(&self, _: Option<store::Store>) {}
    pub fn close(&self) {}
    pub fn load(&self, _: Option<&std::ffi::CStr>) {}
    pub fn guard(&self, _: &str) {}
    pub fn go(&self, _: bool) {}
    pub fn set_dark(&self, _: bool) {}
    pub fn set_theme(&self, _: Option<bool>) {}
    pub fn theme(&self) -> Option<bool> {
        None
    }
    pub fn answer(&self, _: u32, _: Option<&str>) {}
    pub fn choose(&self, _: u32, _: &[std::path::PathBuf]) {}
    pub fn find(&self, _: &str, _: bool) {}
    pub fn find_step(&self, _: &str, _: bool) {}
    pub fn find_clear(&self) {}
    pub fn url(&self) -> Option<String> {
        None
    }
    pub fn show(&self, _: Rect, _: bool, _: &Window) {}
    pub fn hide(&self, _: &mut App) {}
    pub fn stage(&self, _: Option<chasm_protocol::PageSize>, _: &Window) {}
    pub fn unstage(&self) {}
    pub fn return_focus(&self) {}
    pub fn has_focus(&self) -> bool {
        false
    }
    pub fn hold_keys(&self, _: bool) {}
    pub fn focus_when_shown(&self, _: &FocusHandle, _: &mut Window, _: &mut App) {}
    pub fn run(&self, _: &str, _: bool) -> impl Future<Output = Result<String, String>> + use<> {
        std::future::ready(Err("Browser unavailable on Windows".into()))
    }
    pub fn freeze(
        &self,
        _: &Window,
        _: &'static str,
    ) -> impl Future<Output = capture::Freeze> + use<> {
        std::future::ready(capture::Freeze::Failed)
    }
}

pub(super) fn clear(_: &store::Store) -> impl Future<Output = Result<(), String>> + use<> {
    std::future::ready(Ok(()))
}

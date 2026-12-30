//! Installing an app anew without losing it.
//!
//! The app is off the device between being uninstalled and installed. Its
//! copy lies beside the device set until it is installed again, so that
//! whoever comes next can finish what failed or was cut off.
//!
//! | In `.reset-<ID of the simulator>/` | |
//! | --- | --- |
//! | `<bundle ID>.kept/<name>.app` | The app |
//! | `part/` | One that isn't whole yet |

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::sim::DriverError;

const KEPT: &str = ".kept";

/// The apps kept for one simulator.
pub(super) struct Kept(PathBuf);

/// What is done to the simulator.
pub(super) trait Steps {
    fn copy(&self, app: &Path, to: &Path) -> Result<(), DriverError>;
    fn uninstall(&self, bundle: &str) -> Result<(), DriverError>;
    fn install(&self, app: &Path) -> Result<(), DriverError>;
}

impl Kept {
    /// For the simulator `udid` of the device set `set`, on whose volume a
    /// copy costs no space.
    pub fn new(set: &Path, udid: &str) -> Self {
        let beside = set.parent().unwrap_or(set);
        Self(beside.join(format!(".reset-{udid}")))
    }

    /// Those that are whole, by their bundle IDs.
    pub fn all(&self) -> Vec<(String, PathBuf)> {
        let dirs = fs::read_dir(&self.0).into_iter().flatten().flatten();
        dirs.filter_map(|dir| {
            let name = dir.file_name().into_string().ok()?;
            let bundle = name.strip_suffix(KEPT)?.to_owned();
            let mut inside = fs::read_dir(dir.path()).ok()?;
            Some((bundle, inside.next()?.ok()?.path()))
        })
        .collect()
    }

    fn keep(&self, bundle: &str, app: &Path, steps: &dyn Steps) -> Result<PathBuf, DriverError> {
        let part = self.0.join("part");
        remove(&part).map_err(failed)?;
        fs::create_dir_all(&part).map_err(failed)?;
        let name = app.file_name().unwrap_or_default();
        steps.copy(app, &part.join(name))?;
        self.forget(bundle).map_err(failed)?;
        let whole = self.0.join(format!("{bundle}{KEPT}"));
        fs::rename(part, &whole).map_err(failed)?;
        Ok(whole.join(name))
    }

    /// The app is installed, so its copy isn't needed.
    pub fn forget(&self, bundle: &str) -> io::Result<()> {
        remove(&self.0.join(format!("{bundle}{KEPT}")))
    }

    pub fn forget_all(&self) -> io::Result<()> {
        remove(&self.0)
    }

    /// Installs `bundle` anew: what is `installed`, or else what an earlier
    /// reset kept.
    pub fn reset(
        &self,
        bundle: &str,
        installed: Option<&Path>,
        steps: &dyn Steps,
    ) -> Result<(), DriverError> {
        let app = match installed {
            Some(app) => {
                let app = self.keep(bundle, app, steps)?;
                steps.uninstall(bundle)?;
                app
            }
            None => (self.all().into_iter())
                .find_map(|(id, app)| (id == bundle).then_some(app))
                .ok_or_else(|| {
                    DriverError::Failed(format!("no app {bundle} is installed on the device"))
                })?,
        };
        steps.install(&app).map_err(|e| {
            DriverError::Failed(format!(
                "{} is off the device, since installing it again failed: {}. Chasm kept it, and \
                 `chasm device reset {bundle}` puts it back",
                app.file_name().unwrap_or_default().to_string_lossy(),
                e.problem().message
            ))
        })?;
        let _ = remove(&self.0.join("part"));
        let _ = self.forget(bundle);
        // Unless others are in it.
        let _ = fs::remove_dir(&self.0);
        Ok(())
    }
}

fn failed(e: io::Error) -> DriverError {
    DriverError::Failed(format!("the app can't be kept: {e}"))
}

fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// A device with one app, which is a directory with a file.
    struct Device {
        dir: tempfile::TempDir,
        /// The step it stops at.
        breaks: Cell<&'static str>,
        has: RefCell<Option<String>>,
    }

    impl Device {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("X.app")).unwrap();
            fs::write(dir.path().join("X.app/code"), "one").unwrap();
            Self {
                dir,
                breaks: Cell::new(""),
                has: RefCell::new(Some("one".into())),
            }
        }

        fn kept(&self) -> Kept {
            Kept::new(&self.dir.path().join("Devices"), "ID")
        }

        fn at(&self, step: &'static str) -> Result<(), DriverError> {
            match self.breaks.get() == step {
                true => Err(DriverError::Failed(format!("{step} broke"))),
                false => Ok(()),
            }
        }

        fn reset(&self) -> Result<(), DriverError> {
            let app = self.dir.path().join("X.app");
            let has = self.has.borrow().is_some();
            self.kept().reset("a.b", has.then_some(&app), self)
        }
    }

    impl Steps for Device {
        fn copy(&self, app: &Path, to: &Path) -> Result<(), DriverError> {
            fs::create_dir(to).unwrap();
            self.at("copy")?;
            fs::copy(app.join("code"), to.join("code")).unwrap();
            Ok(())
        }

        fn uninstall(&self, _: &str) -> Result<(), DriverError> {
            self.has.take();
            self.at("uninstall")
        }

        fn install(&self, app: &Path) -> Result<(), DriverError> {
            self.at("install")?;
            let code = fs::read_to_string(app.join("code")).unwrap();
            self.has.replace(Some(code));
            Ok(())
        }
    }

    #[test]
    fn an_app_is_never_lost_whatever_step_breaks() {
        for step in ["copy", "uninstall", "install"] {
            let device = Device::new();
            device.breaks.set(step);
            let said = device.reset().unwrap_err().problem().message;
            let has = device.has.borrow().is_some();
            assert_eq!(has, step == "copy");
            // Half a copy is none.
            assert_eq!(device.kept().all().len(), usize::from(!has), "{step}");
            assert_eq!(said.contains("chasm device reset a.b"), step == "install");
            device.breaks.set("");
            device.reset().unwrap();
            assert_eq!(device.has.borrow().as_deref(), Some("one"));
            assert!(!device.kept().0.exists(), "{step} leaves files");
        }
    }
}

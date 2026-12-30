//! SDK paths and launch-local state. Discovery is evidence to compare with
//! a verified process, never proof of ownership by itself.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

#[derive(Debug)]
pub struct Sdk {
    pub root: PathBuf,
    pub emulator: PathBuf,
    pub adb: PathBuf,
    pub avdmanager: PathBuf,
    pub apkanalyzer: PathBuf,
}

impl Sdk {
    /// Resolve before redirecting HOME. An explicit SDK is authoritative.
    pub fn discover(root: Option<&Path>) -> Option<Self> {
        Self::find(root, |key| env::var_os(key).map(PathBuf::from))
    }

    fn find(root: Option<&Path>, var: impl Fn(&str) -> Option<PathBuf>) -> Option<Self> {
        if let Some(root) = root {
            return Self::at(root);
        }
        [
            var("ANDROID_HOME"),
            var("ANDROID_SDK_ROOT"),
            var("HOME").map(|home| home.join("Library/Android/sdk")),
        ]
        .into_iter()
        .flatten()
        .find_map(|path| Self::at(&path))
    }

    fn at(root: &Path) -> Option<Self> {
        let root = root.canonicalize().ok()?;
        let tools = root.join("cmdline-tools");
        let mut bins = directories(&tools);
        bins.sort_by_cached_key(|dir| {
            let name = dir.file_name().unwrap().to_string_lossy();
            (
                name == "latest",
                name.split('.')
                    .filter_map(|s| s.parse::<u32>().ok())
                    .collect::<Vec<_>>(),
            )
        });
        let tool = |name: &str| {
            bins.iter()
                .rev()
                .map(|dir| dir.join("bin").join(name))
                .find(|p| p.is_file())
        };
        let emulator = root.join("emulator/emulator");
        let adb = root.join("platform-tools/adb");
        if !emulator.is_file() || !adb.is_file() {
            return None;
        }
        Some(Self {
            emulator,
            adb,
            avdmanager: tool("avdmanager")?,
            apkanalyzer: tool("apkanalyzer")?,
            root,
        })
    }

    pub fn images(&self) -> Vec<SystemImage> {
        let mut images = Vec::new();
        for api in directories(&self.root.join("system-images")) {
            if !api
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("android-")
            {
                continue;
            }
            for tag in directories(&api) {
                for dir in directories(&tag) {
                    let Ok(props) = fs::read_to_string(dir.join("source.properties")) else {
                        continue;
                    };
                    if !dir.join("system.img").is_file()
                        || !["kernel-ranchu", "kernel-ranchu-64", "kernel-qemu"]
                            .iter()
                            .any(|k| dir.join(k).is_file())
                    {
                        continue;
                    }
                    // TagId can contain multiple tags and differ from the package directory.
                    let package = dir
                        .strip_prefix(&self.root)
                        .unwrap()
                        .iter()
                        .map(|s| s.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(";");
                    images.push(SystemImage {
                        package,
                        revision: property(&props, "Pkg.Revision").map(str::to_owned),
                        dir,
                    });
                }
            }
        }
        images.sort_by(|a, b| a.package.cmp(&b.package));
        images
    }

    /// The caller creates both private directories before spawning the child.
    pub fn isolated(&self, program: &Path, home: &Path, avd_home: &Path) -> Command {
        let mut cmd = Command::new(program);
        let mut java = OsString::from("-Duser.home=\"");
        java.push(home);
        java.push("\"");
        cmd.env("HOME", home)
            .env("ANDROID_HOME", &self.root)
            .env("ANDROID_SDK_ROOT", &self.root)
            .env("ANDROID_AVD_HOME", avd_home)
            .env("ANDROID_EMULATOR_HOME", home.join(".android"))
            .env("ANDROID_USER_HOME", home.join(".android"))
            .env("JAVA_TOOL_OPTIONS", java)
            .env_remove("ANDROID_PREFS_ROOT")
            .env_remove("ANDROID_SDK_HOME")
            .env_remove("TEST_TMPDIR");
        cmd
    }

    /// Target a verified emulator. Pin a transport ID after checking its AVD.
    pub fn adb_command(
        &self,
        home: &Path,
        avd_home: &Path,
        port: Option<u16>,
        target: AdbTarget<'_>,
    ) -> Command {
        let mut cmd = self.isolated(&self.adb, home, avd_home);
        cmd.env("ADB_LOCAL_TRANSPORT_MAX_PORT", "1")
            .env_remove("ADB_VENDOR_KEYS")
            .env_remove("ADB_SERVER_SOCKET")
            .env_remove("ANDROID_ADB_SERVER_ADDRESS")
            .env_remove("ANDROID_ADB_SERVER_PORT")
            .env_remove("ANDROID_SERIAL");
        if let Some(port) = port {
            cmd.arg("-P").arg(port.to_string());
        }
        match target {
            AdbTarget::Serial(serial) => cmd.arg("-s").arg(serial),
            AdbTarget::Transport(id) => cmd.arg("-t").arg(id.to_string()),
        };
        cmd
    }
}

pub enum AdbTarget<'a> {
    Serial(&'a str),
    Transport(u64),
}

#[derive(Debug)]
pub struct SystemImage {
    pub package: String,
    pub revision: Option<String>,
    pub dir: PathBuf,
}

fn directories(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect()
}

fn property<'a>(input: &'a str, key: &str) -> Option<&'a str> {
    input
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

// No Debug or Serialize: the token must stay out of logs and persisted state.
pub struct Discovery {
    pub avd_name: String,
    pub avd_id: String,
    pub avd_dir: PathBuf,
    pub console_port: u16,
    /// Emulator listener, not the ADB server port.
    pub adb_port: u16,
    pub grpc_port: u16,
    pub(crate) token: String,
}

impl Discovery {
    pub fn read(launch_home: &Path, pid: u32) -> Result<Self> {
        let path = launch_home
            .join("Library/Caches/TemporaryItems/avd/running")
            .join(format!("pid_{pid}.ini"));
        let ini = fs::read_to_string(path)?;
        let get = |key| property(&ini, key).with_context(|| format!("missing {key}"));
        Ok(Self {
            avd_name: get("avd.name")?.into(),
            avd_id: get("avd.id")?.into(),
            avd_dir: get("avd.dir")?.into(),
            console_port: get("port.serial")?.parse()?,
            adb_port: get("port.adb")?.parse()?,
            grpc_port: get("grpc.port")?.parse()?,
            token: get("grpc.token")?.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(root: &Path, path: &str, data: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    #[test]
    fn sdk_and_images_use_installed_paths() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let root = home.join("Library/Android/sdk");
        for path in [
            "emulator/emulator",
            "platform-tools/adb",
            "cmdline-tools/latest/bin/avdmanager",
            "cmdline-tools/latest/bin/apkanalyzer",
        ] {
            file(&root, path, "");
        }
        let image = root.join("system-images/android-36/google_apis_ps16k/arm64-v8a");
        file(
            &image,
            "source.properties",
            "SystemImage.TagId=google_apis,page_size_16kb\nPkg.Revision=7",
        );
        file(&image, "system.img", "");
        let sdk = Sdk::find(None, |key| {
            Some(if key == "HOME" {
                home.clone()
            } else {
                home.join("missing")
            })
        })
        .unwrap();
        assert_eq!(sdk.root, root);
        assert!(sdk.images().is_empty());
        file(&image, "kernel-ranchu", "");
        let images = sdk.images();
        assert_eq!(
            images[0].package,
            "system-images;android-36;google_apis_ps16k;arm64-v8a"
        );
        assert_eq!(images[0].revision.as_deref(), Some("7"));

        let cmd = sdk.adb_command(
            Path::new("/private home"),
            Path::new("/avds"),
            Some(15047),
            AdbTarget::Transport(9),
        );
        let env: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.map(|v| v.to_str().unwrap())))
            .collect();
        for key in [
            "ANDROID_PREFS_ROOT",
            "ANDROID_SDK_HOME",
            "TEST_TMPDIR",
            "ADB_SERVER_SOCKET",
            "ADB_VENDOR_KEYS",
        ] {
            assert_eq!(env[key], None);
        }
        assert_eq!(env["ADB_LOCAL_TRANSPORT_MAX_PORT"], Some("1"));
        assert_eq!(env["HOME"], Some("/private home"));
        assert_eq!(env["ANDROID_AVD_HOME"], Some("/avds"));
        assert_eq!(env["ANDROID_USER_HOME"], Some("/private home/.android"));
        assert_eq!(env["ANDROID_EMULATOR_HOME"], env["ANDROID_USER_HOME"]);
        assert_eq!(
            env["JAVA_TOOL_OPTIONS"],
            Some("-Duser.home=\"/private home\"")
        );
        assert!(cmd.get_args().eq(["-P", "15047", "-t", "9"]));
    }

    #[test]
    fn discovery_preserves_padding() {
        let home = tempfile::tempdir().unwrap();
        file(
            home.path(),
            "Library/Caches/TemporaryItems/avd/running/pid_123.ini",
            "avd.name=a\navd.id=a\navd.dir=/avds/a.avd\nport.serial=5580\nport.adb=5581\ngrpc.port=18655\ngrpc.token=YQ==\n",
        );
        let record = Discovery::read(home.path(), 123).unwrap();
        assert_eq!(record.token, "YQ==");
        assert_eq!(record.grpc_port, 18655);
    }
}

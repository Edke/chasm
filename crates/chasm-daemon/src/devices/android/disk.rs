use super::*;

pub(super) fn normalized(path: &Path) -> PathBuf {
    for parent in path.ancestors() {
        if let Ok(mut canonical) = parent.canonicalize() {
            if parent != path {
                canonical.push(path.strip_prefix(parent).unwrap());
            }
            return canonical;
        }
    }
    path.to_owned()
}

pub(super) fn images(sdk: &Sdk) -> Result<Vec<Runtime>> {
    let abi = if cfg!(target_arch = "aarch64") {
        "arm64-v8a"
    } else {
        "x86_64"
    };
    let mut images = Vec::new();
    for image in sdk.images() {
        let mut parts = image.package.split(';').skip(1);
        let Some(api) = parts
            .next()
            .and_then(|s| s.strip_prefix("android-"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let tag = parts.next().unwrap_or_default();
        if parts.next() != Some(abi) {
            continue;
        }
        let mut name = match api {
            29..=30 => format!("Android {}", api - 19),
            31 => "Android 12".into(),
            32 => "Android 12L".into(),
            33..=37 => format!("Android {}", api - 20),
            _ => format!("Android API {api}"),
        };
        let default = tag == "default";
        if !default {
            name.push_str(&format!(" ({})", tag.replace('_', " ")));
        }
        let models = [
            ("pixel_6", "Pixel 6"),
            ("pixel_7", "Pixel 7"),
            ("pixel_8", "Pixel 8"),
            ("pixel_9", "Pixel 9"),
            ("medium_phone", "Medium Phone"),
            ("pixel_tablet", "Pixel Tablet"),
        ]
        .into_iter()
        .map(|(id, name)| Kind {
            id: id.into(),
            name: name.into(),
        })
        .collect();
        images.push((
            api,
            default,
            Runtime {
                system: Kind {
                    name,
                    id: image.package,
                },
                models,
            },
        ));
    }
    if images.is_empty() {
        return Err(missing(&format!(
            "Install an Android {abi} system image with SDK Manager"
        )));
    }
    images.sort_by_key(|(api, default, _)| (*api, *default));
    Ok(images.into_iter().map(|(_, _, runtime)| runtime).collect())
}

pub(super) struct Avd {
    pub id: String,
    pub dir: PathBuf,
    pub ini: PathBuf,
    pub home: PathBuf,
}

pub(super) fn no_link(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => Err(failed(format!("Unexpected symlink at {}", path.display()))),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

fn directory(path: &Path) -> Result<()> {
    no_link(path)?;
    if !path.is_dir() {
        fs::create_dir(path).map_err(failed)?;
    }
    Ok(())
}

impl AndroidDriver {
    pub(super) fn ids(&self) -> Result<Vec<String>> {
        self.check_root()?;
        let mut ids = std::collections::BTreeSet::new();
        for dir in [&self.root, &self.avds] {
            if !dir.try_exists().map_err(failed)? {
                continue;
            }
            for entry in fs::read_dir(dir).map_err(failed)? {
                let name = entry.map_err(failed)?.file_name();
                let Some(name) = name.to_str() else { continue };
                let id = if dir == &self.root {
                    name.strip_prefix("home-")
                } else {
                    name.strip_suffix(".ini")
                        .or_else(|| name.strip_suffix(".avd"))
                };
                if let Some(id) = id {
                    ids.insert(id.to_owned());
                }
            }
        }
        Ok(ids.into_iter().collect())
    }
    fn check_root(&self) -> Result<()> {
        for path in [self.root.parent().unwrap(), &self.root, &self.avds] {
            no_link(path)?;
        }
        Ok(())
    }
    pub(super) fn paths(&self, id: &str) -> Result<Avd> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(failed("Invalid AVD name"));
        }
        self.check_root()?;
        let avd = Avd {
            id: id.into(),
            dir: self.avds.join(format!("{id}.avd")),
            ini: self.avds.join(format!("{id}.ini")),
            home: self.root.join(format!("home-{id}")),
        };
        for path in [
            &avd.dir,
            &avd.ini,
            &avd.home,
            &avd.home.join(".android"),
            &avd.home.join(".emulator_console_auth_token"),
        ] {
            no_link(path)?;
        }
        let mut path = avd.home.clone();
        for part in ["Library", "Caches", "TemporaryItems", "avd", "running"] {
            path.push(part);
            no_link(&path)?;
        }
        Ok(avd)
    }
    pub(super) fn make(
        &self,
        name: &str,
        build: impl FnOnce(&Avd) -> Result<()>,
    ) -> Result<String> {
        let avd = self.destination(name)?;
        if let Err(e) = build(&avd) {
            // destination reserved three previously absent paths. Neither
            // the SDK nor cp necessarily published the sibling ini yet.
            let _ = avd.remove();
            return Err(e);
        }
        Ok(avd.id)
    }
    pub(super) fn destination(&self, name: &str) -> Result<Avd> {
        let avd = self.paths(&name.replace(' ', "_"))?;
        if avd.dir.try_exists().map_err(failed)?
            || avd.ini.try_exists().map_err(failed)?
            || avd.home.try_exists().map_err(failed)?
        {
            return Err(failed("AVD already exists"));
        }
        for path in [
            self.root.parent().unwrap(),
            &self.root,
            &self.avds,
            &avd.home,
            &avd.home.join(".android"),
        ] {
            directory(path)?;
        }
        Ok(avd)
    }
    pub(super) fn avd(&self, id: &str) -> Result<Avd> {
        let avd = self.paths(id)?;
        avd.check()?;
        Ok(avd)
    }
}

impl Avd {
    pub fn remove(&self) -> Result<()> {
        for path in [&self.dir, &self.home, &self.ini] {
            let result = if path == &self.ini {
                fs::remove_file(path)
            } else {
                fs::remove_dir_all(path)
            };
            if let Err(e) = result
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(failed(e));
            }
        }
        Ok(())
    }
    pub fn command(&self, sdk: &Sdk, program: &Path) -> Command {
        let mut cmd = sdk.isolated(program, &self.home, self.dir.parent().unwrap());
        cmd.env_remove("ADB_SERVER_SOCKET")
            .env_remove("ANDROID_ADB_SERVER_ADDRESS")
            .env_remove("ANDROID_SERIAL")
            .env_remove("ANDROID_ADB_SERVER_PORT")
            .env_remove("ADB_VENDOR_KEYS");
        cmd
    }
    pub fn check(&self) -> Result<()> {
        no_link(&self.dir)?;
        no_link(&self.ini)?;
        if !self.dir.is_dir() || !self.ini.is_file() {
            return Err(DriverError::Gone);
        }
        let ini = fs::read_to_string(&self.ini).map_err(failed)?;
        let mut paths = ini
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(k, _)| k.trim() == "path")
            .map(|(_, v)| Path::new(v.trim()));
        if paths.next().map(normalized).as_ref() != Some(&self.dir) || paths.next().is_some() {
            return Err(failed("AVD path doesn't match Chasm's device set"));
        }
        for file in ["config.ini", "hardware-qemu.ini"] {
            no_link(&self.dir.join(file))?;
        }
        Ok(())
    }
    // The emulator opens disk images and lock files by name inside the
    // AVD. A symlink there could redirect those writes to a different AVD.
    pub fn check_disk(&self) -> Result<()> {
        let mut dirs = vec![self.dir.clone(), self.home.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let kind = entry.file_type().map_err(failed)?;
                if kind.is_symlink() {
                    return Err(failed("Unexpected link in Android device"));
                }
                if kind.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        Ok(())
    }
    pub fn copy_from(&self, base: &Self) -> Result<()> {
        let copy = |flags: &str| {
            execute(
                Command::new("/bin/cp")
                    .arg(flags)
                    .arg(&base.dir)
                    .arg(&self.dir),
                Duration::from_secs(180),
            )
        };
        if !cfg!(target_os = "macos") || copy("-cR").is_err() {
            if self.dir.exists() {
                fs::remove_dir_all(&self.dir).map_err(failed)?;
            }
            copy("-R")?;
        }
        for entry in fs::read_dir(&self.dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            if name == "snapshots"
                || name == "emu-launch-params.txt"
                || name.to_string_lossy().ends_with(".lock")
            {
                if entry.file_type().map_err(failed)?.is_dir() {
                    fs::remove_dir_all(entry.path())
                } else {
                    fs::remove_file(entry.path())
                }
                .map_err(failed)?;
            }
        }
        self.rewrite(base)?;
        self.check()
    }

    pub fn rewrite(&self, base: &Self) -> Result<()> {
        for file in ["hardware-qemu.ini", "config.ini", ""] {
            let (src, dest) = if file.is_empty() {
                (base.ini.clone(), self.ini.clone())
            } else {
                let path = self.dir.join(file);
                (path.clone(), path)
            };
            no_link(&src)?;
            if file == "hardware-qemu.ini" && !src.exists() {
                continue;
            }
            let text = fs::read_to_string(src).map_err(failed)?;
            let mut output = String::new();
            for line in text.lines() {
                let key = line
                    .split_once('=')
                    .map(|(k, _)| k.trim())
                    .unwrap_or_default();
                if key == "hw.keyboard" || key == "path.rel" {
                    continue;
                }
                match key {
                    "avd.name" | "avd.id" | "AvdId" | "avd.ini.displayname" => {
                        output.push_str(&format!("{key}={}", self.id))
                    }
                    _ => {
                        if let Some((key, value)) = line.split_once('=')
                            && Path::new(value.trim()).is_absolute()
                            && let Ok(relative) =
                                normalized(Path::new(value.trim())).strip_prefix(&base.dir)
                        {
                            let mut dest = self.dir.clone();
                            if !relative.as_os_str().is_empty() {
                                dest.push(relative);
                            }
                            output.push_str(&format!("{key}={}", dest.display()));
                        } else {
                            output.push_str(&line.replace(
                                &*base.dir.to_string_lossy(),
                                &self.dir.to_string_lossy(),
                            ));
                        }
                    }
                }
                output.push('\n');
            }
            if file == "config.ini" {
                output.push_str("hw.keyboard=yes\n");
            }
            chasm_run::session_dir::write_atomic(
                dest.parent().unwrap(),
                dest.file_name().unwrap().to_str().unwrap(),
                output.as_bytes(),
            )
            .map_err(failed)?;
        }
        Ok(())
    }
}

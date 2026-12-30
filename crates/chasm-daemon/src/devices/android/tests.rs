use super::*;
use std::os::unix::fs::symlink;

fn file(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn fake_sdk(root: &Path) -> Sdk {
    for path in [
        "emulator/emulator",
        "platform-tools/adb",
        "cmdline-tools/latest/bin/avdmanager",
        "cmdline-tools/latest/bin/apkanalyzer",
    ] {
        file(&root.join(path), "");
    }
    Sdk::discover(Some(root)).unwrap()
}

#[test]
fn installed_images_require_kernel_and_host_abi() {
    let temp = tempfile::tempdir().unwrap();
    let sdk = fake_sdk(temp.path());
    let abi = if cfg!(target_arch = "aarch64") {
        "arm64-v8a"
    } else {
        "x86_64"
    };
    let path = sdk.root.join("system-images/android-36/default");
    for arch in ["wrong", abi] {
        for name in ["source.properties", "system.img"] {
            file(&path.join(arch).join(name), "");
        }
    }
    file(&path.join("wrong/kernel-ranchu"), "");
    assert!(matches!(
        disk::images(&sdk),
        Err(DriverError::MissingToolchain {
            platform: DevicePlatform::Android,
            ..
        })
    ));
    file(&path.join(abi).join("kernel-ranchu"), "");
    let images = disk::images(&sdk).unwrap();
    let mut tagged = images[0].clone();
    tagged.system.id = format!("system-images;android-36;google_apis;{abi}");
    tagged.system.name = "Android 16 (google apis)".into();
    for asked in ["36", "16", "API 36", "Android 16"] {
        let pick = |systems: &[Runtime]| {
            super::super::pick(DevicePlatform::Android, systems, None, Some(asked))
                .unwrap()
                .1
                .id
                .clone()
        };
        assert_eq!(pick(std::slice::from_ref(&tagged)), tagged.system.id);
        assert_eq!(
            pick(&[tagged.clone(), images[0].clone()]),
            images[0].system.id
        );
    }
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0].system.id,
        format!("system-images;android-36;default;{abi}")
    );
}

fn fixture(driver: &AndroidDriver) -> disk::Avd {
    let base = driver.destination("Chasm base").unwrap();
    file(&base.ini, &format!("path={}\n", base.dir.display()));
    file(
        &base.dir.join("config.ini"),
        "hw.keyboard = no\nAvdId=Chasm_base\n",
    );
    file(
        &base.dir.join("hardware-qemu.ini"),
        &format!(
            "avd.name = Chasm_base\navd.id = Chasm_base\ndisk.dataPartition.path = {}/userdata.img\n",
            base.dir.display()
        ),
    );
    base
}

#[test]
fn clone_rewrites_disk_references_and_enables_keyboard() {
    let temp = tempfile::tempdir().unwrap();
    let alias = temp.path().join("alias");
    symlink(temp.path(), &alias).unwrap();
    let d = AndroidDriver::new(&alias.join("data"));
    assert_eq!(
        d.root,
        temp.path()
            .canonicalize()
            .unwrap()
            .join("data/android-avds")
    );
    let base = fixture(&d);
    let aliased = alias.join("data/android-avds/avds/Chasm_base.avd");
    file(&base.ini, &format!("path={}\n", aliased.display()));
    base.check().unwrap();
    let clone = d.destination("Chasm clone").unwrap();
    fs::create_dir(&clone.dir).unwrap();
    for file in ["config.ini", "hardware-qemu.ini"] {
        fs::copy(base.dir.join(file), clone.dir.join(file)).unwrap();
    }
    clone.rewrite(&base).unwrap();
    clone.check().unwrap();
    let hardware = fs::read_to_string(clone.dir.join("hardware-qemu.ini")).unwrap();
    assert!(hardware.contains(&format!("{}/userdata.img", clone.dir.display())));
    assert!(!hardware.contains("Chasm_base"));
    let config = fs::read_to_string(clone.dir.join("config.ini")).unwrap();
    assert!(!config.contains("Chasm_base") && !config.contains("no"));
    assert!(config.contains("hw.keyboard=yes"));
}

#[test]
fn partial_avds_remain_visible_until_deleted() {
    let temp = tempfile::tempdir().unwrap();
    let driver = AndroidDriver::new(temp.path());
    for only in ["home", "dir", "ini"] {
        let avd = driver.destination("Chasm partial").unwrap();
        if only != "home" {
            fs::remove_dir_all(&avd.home).unwrap();
            if only == "dir" {
                fs::create_dir(&avd.dir).unwrap();
            } else {
                file(&avd.ini, "");
            }
        }
        assert_eq!(driver.list().unwrap()[0].udid, avd.id);
        driver.delete(&avd.id).unwrap();
        assert!(driver.ids().unwrap().is_empty());
    }
}

#[test]
fn deletion_never_follows_paths_or_links() {
    let temp = tempfile::tempdir().unwrap();
    let d = AndroidDriver::new(temp.path());
    let base = fixture(&d);
    let outside = temp.path().join("outside");
    file(&outside.join("keep"), "keep");
    file(&base.ini, &format!("path={}\n", outside.display()));
    assert!(base.check().is_err());
    d.delete(&base.id).unwrap();
    assert!(outside.join("keep").exists());
    let base = fixture(&d);
    fs::rename(&base.dir, temp.path().join("original")).unwrap();
    symlink(&outside, &base.dir).unwrap();
    assert!(d.delete(&base.id).is_err());
    assert!(outside.join("keep").exists());
    assert!(d.delete("../outside").is_err());
}

/// This test program at `path`, idle until its input ends. A system tool
/// won't do: macOS kills a copy of one, and one that is part of a single
/// coreutils program goes by the name it is run as.
fn idle(path: &Path) -> Command {
    if !path.exists() {
        fs::copy(std::env::current_exe().unwrap(), path).unwrap();
    }
    let mut command = Command::new(path);
    command
        .args(["--ignored", "--exact", "devices::android::tests::idles"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    command
}

#[test]
#[ignore = "a program for another test"]
fn idles() {
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
}

#[test]
fn interrupted_spawn_recovers_only_the_private_emulator_and_stops_without_rpc() {
    use std::os::unix::process::CommandExt;

    let temp = tempfile::tempdir().unwrap();
    let driver = AndroidDriver::new(temp.path());
    let avd = fixture(&driver);
    let sdk = fake_sdk(temp.path());
    // An idle process with no discovery file or RPC listener exercises
    // both process-table recovery and fallback shutdown.
    let qemu = sdk.root.join("emulator/qemu/qemu-system-test");
    fs::create_dir_all(qemu.parent().unwrap()).unwrap();
    let mut child = idle(&qemu)
        .env("HOME", &avd.home)
        .process_group(0)
        .spawn()
        .unwrap();
    let mut helper = idle(&qemu)
        .env("HOME", temp.path())
        .process_group(child.id() as i32)
        .spawn()
        .unwrap();
    let unrelated = temp.path().join("qemu-system-other");
    let mut other = idle(&unrelated).process_group(0).spawn().unwrap();
    let external = driver.count(None).unwrap();
    assert!(external.contains_key(&format!("external:{}", child.id())));
    assert!(!external.contains_key(&format!("external:{}", helper.id())));
    assert!(!external.contains_key(&format!("external:{}", other.id())));
    let record = serde_json::json!({"pid":0,"start_us":0,"launch_home":avd.home,"avd_dir":avd.dir,
        "adb_serial":"emulator-5554","adb_port":15047,"grpc_port":19000,"console":5554,
        "server":std::process::id(),"server_start":1});
    file(&avd.home.join("launch.json"), &record.to_string());
    let run = avd.record().unwrap().unwrap();
    assert_eq!(run.pid, child.id());
    assert_eq!(Some(run.start_us), sample::start_us(child.id() as i32));
    let counted = driver.count(Some(&sdk)).unwrap();
    assert_eq!(counted.get(&avd.id), Some(&run.start_us));
    assert!(!counted.contains_key(&format!("external:{}", child.id())));
    driver.shutdown(&avd.id).unwrap();
    assert!(helper.try_wait().unwrap().is_none());
    drop(helper.stdin.take());
    helper.wait().unwrap();
    assert!(other.try_wait().unwrap().is_none());
    drop(other.stdin.take());
    other.wait().unwrap();
    assert!(child.try_wait().unwrap().is_some());
    assert!(avd.record().unwrap().is_none());
}

#[test]
fn stale_pid_and_broken_neighbor_do_not_block_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let d = AndroidDriver::new(temp.path());
    let base = fixture(&d);
    let pid = std::process::id();
    let record = serde_json::json!({"pid":pid,"start_us":1,"launch_home":base.home,"avd_dir":base.dir,
       "adb_serial":"emulator-5554","adb_port":15047,"grpc_port":19000,"console":5554,"server":pid,"server_start":1});
    file(&base.home.join("launch.json"), &record.to_string());
    let sdk = fake_sdk(temp.path());
    assert!(base.record().unwrap().unwrap().verify(&sdk, &base).is_err());
    file(&d.set().join("broken.ini"), "path=/missing");
    let sims = d.list().unwrap();
    assert_eq!(
        sims.iter().find(|s| s.udid == base.id).unwrap().power,
        Power::Off
    );
    d.shutdown(&base.id).unwrap();
    assert!(!base.home.join("launch.json").exists());
    assert!(base.dir.is_dir());
}

#[test]
fn either_listener_reserves_the_pair() {
    let first = running::pair(&[]).unwrap();
    assert_ne!(running::pair(&[first + 1]).unwrap(), first);
    for port in [first, first + 1] {
        let _busy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        assert_ne!(running::pair(&[]).unwrap(), first);
    }
}

#[test]
fn shell_arguments_stay_data() {
    assert_eq!(
        guest::quote("app://x?a='&b=$(id)"),
        r#"'app://x?a='\''&b=$(id)'"#
    );
    assert!(guest::package("org.app; id").is_err());
    let output = "priority=0\nother/.Main\norg.app/.A$B\n";
    assert_eq!(guest::activity(output, "org.app").unwrap(), "org.app/.A$B");
    assert!(guest::activity(output, "missing").is_err());
}

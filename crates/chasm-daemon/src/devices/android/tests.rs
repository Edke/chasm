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
    let d = AndroidDriver::new(temp.path());
    let base = fixture(&d);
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
fn deletion_never_follows_paths_or_links() {
    let temp = tempfile::tempdir().unwrap();
    let d = AndroidDriver::new(temp.path());
    let base = fixture(&d);
    let outside = temp.path().join("outside");
    file(&outside.join("keep"), "keep");
    let ini = fs::read(&base.ini).unwrap();
    file(&base.ini, &format!("path={}\n", outside.display()));
    assert!(d.delete(&base.id).is_err());
    fs::write(&base.ini, ini).unwrap();
    fs::rename(&base.dir, temp.path().join("original")).unwrap();
    symlink(&outside, &base.dir).unwrap();
    assert!(d.delete(&base.id).is_err());
    assert!(outside.join("keep").exists());
    assert!(d.delete("../outside").is_err());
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

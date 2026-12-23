//! One-click browser connect: a real `d1vd` registers itself with a browser in a temporary
//! home, and what it registered is started the way Chrome starts it.
#![cfg(unix)]

mod fake_agent;

use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use d1v_chrome::manifest::{EXTENSION_ID, HOST_NAME, browsers};
use fake_agent::World;
use serde_json::{Value, json};

fn browser<'a>(status: &'a Value, id: &str) -> &'a Value {
    let list = status["browsers"].as_array().unwrap();
    list.iter().find(|browser| browser["id"] == id).unwrap()
}

#[test]
fn connect_registers_d1vd_and_chrome_can_start_it() {
    let mut world = World::new();
    let chrome = browsers()[0];
    assert_eq!(chrome.id, "chrome");

    let status = world.client.call("chrome.status", json!({}));
    assert_eq!(browser(&status, "chrome")["installed"], false);
    assert_eq!(status["connected"], json!([]));
    assert_eq!(status["store_url"], Value::Null);
    assert_eq!(status["extension_path"], Value::Null);

    fs::create_dir_all(world.home.join(chrome.data_dir)).unwrap();
    let status = world.client.call("chrome.connect", json!({"browser":null}));
    assert_eq!(browser(&status, "chrome")["installed"], true);
    assert_eq!(browser(&status, "chrome")["registered"], true);
    assert_eq!(browser(&status, "chrome")["name"], "Google Chrome");
    // Browsers that are not there are left alone.
    assert_eq!(browser(&status, "brave")["registered"], false);
    let extension = Path::new(status["extension_path"].as_str().unwrap());
    assert!(extension.join("manifest.json").is_file());
    assert!(extension.join("background.js").is_file());

    let manifest = chrome
        .manifest_path(&world.home)
        .with_file_name(format!("{HOST_NAME}.json"));
    let manifest: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    let launcher = manifest["path"].as_str().unwrap();
    let script = fs::read_to_string(launcher).unwrap();
    assert!(script.contains("d1vd' --chrome-bridge \"$@\""), "{script}");

    let refused = world
        .client
        .try_call("chrome.connect", json!({"browser":"netscape"}))
        .unwrap_err();
    assert!(refused["message"].as_str().unwrap().contains("netscape"));

    // Another extension is turned away.
    let other = Command::new(launcher)
        .arg("chrome-extension://abcdefghijklmnopabcdefghijklmnop/")
        .env_clear()
        .env("HOME", &world.home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(other.status.code(), Some(2));
    assert!(other.stdout.is_empty());

    let mut bridge = Command::new(launcher)
        .arg(format!("chrome-extension://{EXTENSION_ID}/"))
        .env_clear()
        .env("HOME", &world.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let hello = json!({"type":"hello","version":"1","control":true,
        "browser":"Google Chrome","install_id":"one"})
    .to_string();
    let mut input = bridge.stdin.take().unwrap();
    input
        .write_all(&(hello.len() as u32).to_ne_bytes())
        .unwrap();
    input.write_all(hello.as_bytes()).unwrap();
    let start = Instant::now();
    loop {
        let status = world.client.call("chrome.status", json!({}));
        if status["connected"] == json!(["Google Chrome"]) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{status}");
        sleep(Duration::from_millis(50));
    }
    // Chrome closing its end ends the bridge.
    drop(input);
    let mut output = bridge.stdout.take().unwrap();
    output.read_to_end(&mut Vec::new()).unwrap();
    assert!(bridge.wait().unwrap().success());
}

//! Shows what a device answers about itself. Only reads: it knows no request that
//! changes anything.
//!
//! `CARACAL_HOST=... CARACAL_USER=admin CARACAL_PASSWORD=... cargo run -p nvr-dvrip --example ask`
//! asks what is needed to tell which cameras can move. Other names may be given as
//! arguments: `ask SystemFunction NetWork.RemoteDeviceV3`.
//!
//! `ask camera 5` tries to learn from a recorder what its fifth camera is.
//!
//! Serial numbers, addresses, accounts and passwords are hidden, so the result can be shared.

use std::env::var;

use nvr_dvrip::{Connection, DEFAULT_PORT, msg};
use serde_json::{Value, json};
use tokio::net::TcpStream;

const ABILITIES: [&str; 8] = [
    "SystemFunction",
    "ChannelSystemFunction",
    "ChannelSystemFunction@0",
    "ChannelAbility",
    "PTZProtocol",
    "bypass@SystemFunction",
    "NetUse.DigitalAbility",
    "DigitalChannelAbility",
];
const SETTINGS: [&str; 8] = [
    "Uart.PTZ",
    "Uart.PTZPreset",
    "General.PtzCtrlMode",
    "General.IdlePTZstate",
    "NetWork.RemoteDeviceV3",
    "NetWork.RemoteDevice",
    "NetWork.ChnStatus",
    "NetWork.ChnMode",
];

/// Nobody documents how, so these are guesses. `#` is the channel.
const OF_A_CAMERA: [&str; 20] = [
    "SystemInfo",
    "SystemInfo.[#]",
    "SystemInfo@#",
    "bypass@SystemInfo",
    "bypass@SystemInfo.[#]",
    "ChannelSystemInfo",
    "ChannelSystemInfo.[#]",
    "ChannelSystemInfo@#",
    "ChannelInfo",
    "ChannelInfo.[#]",
    "ChnInfo",
    "ChannelVersion",
    "ChnVersion",
    "DigitalVersion",
    "IPCVersion",
    "NetWork.ChnVersion",
    "NetWork.ChnInfo",
    "NetWork.ChnStatus.[#]",
    "NetWork.RemoteDeviceV3.[#]",
    "SystemFunction.[#]",
];

#[tokio::main]
async fn main() {
    let host = var("CARACAL_HOST").expect("CARACAL_HOST");
    let port = var("CARACAL_PORT").map_or(DEFAULT_PORT, |p| p.parse().expect("CARACAL_PORT"));
    let user = var("CARACAL_USER").unwrap_or_else(|_| "admin".into());
    let password = var("CARACAL_PASSWORD").unwrap_or_default();
    let mut names: Vec<String> = std::env::args().skip(1).collect();
    let mut asked: Vec<(u16, String)> = vec![];
    let mut body = None;
    if let [what, number] = names.as_slice()
        && what == "camera"
    {
        let channel = number.parse::<u16>().expect("the number of a camera").saturating_sub(1);
        for pattern in OF_A_CAMERA {
            let name = pattern.replace('#', &channel.to_string());
            asked.extend(
                [msg::SYSTEM_INFO, msg::ABILITY_GET, msg::CONFIG_GET].map(|id| (id, name.clone())),
            );
        }
        body = Some(json!({ "Channel": channel }));
        names.clear();
    }
    if names.is_empty() && asked.is_empty() {
        asked.push((msg::SYSTEM_INFO, "SystemInfo".into()));
        asked.extend(ABILITIES.map(|n| (msg::ABILITY_GET, n.to_owned())));
        asked.extend(SETTINGS.map(|n| (msg::CONFIG_GET, n.to_owned())));
    }
    for name in names {
        asked.extend(
            [msg::SYSTEM_INFO, msg::ABILITY_GET, msg::CONFIG_GET].map(|id| (id, name.clone())),
        );
    }
    for (id, name) in asked {
        // A new connection each time: some devices hang up on names they do not know.
        let tcp = TcpStream::connect((host.as_str(), port)).await.expect("connecting");
        let mut device = Connection::login(tcp, &user, &password).await.expect("login");
        match device.request(id, &name, body.clone()).await {
            Ok(mut answer) => {
                hide(&mut answer);
                println!("{id} {name}: {answer:#}");
            }
            Err(e) => println!("{id} {name}: {e}"),
        }
    }
}

fn hide(value: &mut Value) {
    const PRIVATE: [&str; 9] =
        ["serial", "sn", "pass", "user", "mac", "ip", "addr", "sessionid", "url"];
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                let name = name.to_lowercase();
                let private = PRIVATE.iter().any(|p| match p.len() {
                    0..=2 => name == *p || name.ends_with(p) && name.len() < 8,
                    _ => name.contains(p),
                });
                if private && (value.is_string() || value.is_number()) {
                    *value = "(hidden)".into();
                } else {
                    hide(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(hide),
        _ => {}
    }
}

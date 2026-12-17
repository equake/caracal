//! Finds out how a camera moves diagonally. It MOVES the camera, a little each time.
//!
//! `CARACAL_HOST=... CARACAL_USER=admin CARACAL_PASSWORD=... cargo run -p nvr-dvrip
//! --example diagonals -- 5` tries the fifth camera of a recorder. Watch the camera and
//! answer what it did.

use std::env::var;
use std::io::{BufRead, Write};
use std::time::Duration;

use nvr_dvrip::{Connection, DEFAULT_PORT, msg};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

const START: i32 = 65535;
const STOP: i32 = -1;
const MOVE: Duration = Duration::from_secs(2);
const STEP: Duration = Duration::from_millis(200);

/// Commands sent one after the other for as long as the movement lasts.
const TRIALS: [(&str, &[&str], bool); 5] = [
    ("only left, to compare", &["DirectionLeft"], false),
    ("the usual name", &["DirectionLeftUp"], false),
    ("the other name", &["DirectionUpLeft"], false),
    ("left and up together", &["DirectionLeft", "DirectionUp"], false),
    ("left and up in turns", &["DirectionLeft", "DirectionUp"], true),
];

#[tokio::main]
async fn main() {
    let camera: u16 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .filter(|c| *c > 0)
        .expect("give the number of the camera, from 1");
    let mut answers = vec![];
    for (name, commands, turns) in TRIALS {
        ask(&format!("\nNext: {name}. Watch the camera and press Enter."));
        let mut device = connect().await;
        let mut replies = vec![];
        for command in commands {
            replies.push(send(&mut device, camera - 1, command, START).await);
            if turns {
                break;
            }
        }
        if turns {
            let rounds = MOVE.as_millis() / STEP.as_millis();
            for command in commands.iter().cycle().skip(1).take(rounds as usize) {
                sleep(STEP).await;
                send(&mut device, camera - 1, command, START).await;
            }
        } else {
            sleep(MOVE).await;
        }
        for command in commands {
            let mut reply = send(&mut device, camera - 1, command, STOP).await;
            if reply.starts_with("failed") {
                device = connect().await;
                reply = send(&mut device, camera - 1, command, STOP).await;
            }
            replies.push(reply);
        }
        let seen =
            ask("It moved: d = diagonally, h = only sideways, v = only up, n = not at all: ");
        answers.push(format!("{name}: {seen} ({})", replies.join(", ")));
    }
    println!("\nResult:\n{}", answers.join("\n"));
}

async fn connect() -> Connection<TcpStream> {
    let host = var("CARACAL_HOST").expect("CARACAL_HOST");
    let port = var("CARACAL_PORT").map_or(DEFAULT_PORT, |p| p.parse().expect("CARACAL_PORT"));
    let user = var("CARACAL_USER").unwrap_or_else(|_| "admin".into());
    let password = var("CARACAL_PASSWORD").unwrap_or_default();
    let tcp = TcpStream::connect((host.as_str(), port)).await.expect("connecting");
    Connection::login(tcp, &user, &password).await.expect("login")
}

async fn send(
    device: &mut Connection<TcpStream>,
    channel: u16,
    command: &str,
    preset: i32,
) -> String {
    let body = json!({
        "Command": command,
        "Parameter": {
            "AUX": { "Number": 0, "Status": "On" },
            "Channel": channel,
            "MenuOpts": "Enter",
            "POINT": { "bottom": 0, "left": 0, "right": 0, "top": 0 },
            "Pattern": "SetBegin",
            "Preset": preset,
            "Step": 5,
            "Tour": 0,
        },
    });
    let request = device.request(msg::PTZ, "OPPTZControl", Some(body));
    match timeout(Duration::from_secs(1), request).await {
        Ok(Ok(answer)) => answer["Ret"].to_string(),
        Ok(Err(e)) => format!("failed: {e}"),
        // Sent all the same: some devices never answer.
        Err(_) => "no answer".into(),
    }
}

fn ask(question: &str) -> String {
    print!("{question}");
    std::io::stdout().flush().expect("output");
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).expect("input");
    answer.trim().to_owned()
}

use std::fs;
use tokio::net::UdpSocket;

const WSJTX_MAGIC: u32 = 0xadbccbda;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return Ok(());
    }

    let mut target = "127.0.0.1:2238".to_string();
    let mut payload_bytes: Option<Vec<u8>> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" | "-t" if i + 1 < args.len() => {
                target = args[i + 1].clone();
                i += 2;
            }
            "--file" | "-f" if i + 1 < args.len() => {
                payload_bytes = Some(fs::read(&args[i + 1])?);
                i += 2;
            }
            "--wsjtx-heartbeat" => {
                if target == "127.0.0.1:2238" {
                    target = "127.0.0.1:2237".to_string();
                }
                payload_bytes = Some(build_wsjtx_heartbeat("JTDX-REPLAY"));
                i += 1;
            }
            other => {
                if other.contains(':') && payload_bytes.is_none() && i == 0 {
                    target = other.to_string();
                } else {
                    payload_bytes = Some(other.as_bytes().to_vec());
                }
                i += 1;
            }
        }
    }

    let data = payload_bytes.unwrap_or_else(|| {
        b"<CALL:6>JA1ABC<QSO_DATE:8>20261223<TIME_ON:6>001530<BAND:3>20M<FREQ:9>14.074000<MODE:3>FT8<RST_SENT:3>-10<RST_RCVD:3>-08<STATION_CALLSIGN:6>BG7XXX<EOR>".to_vec()
    });

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let sent = socket.send_to(&data, &target).await?;
    println!("sent {sent} bytes to {target}");
    Ok(())
}

fn build_wsjtx_heartbeat(client_id: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&WSJTX_MAGIC.to_be_bytes());
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // Type 0: Heartbeat
    buf.extend_from_slice(&(client_id.len() as u32).to_be_bytes());
    buf.extend_from_slice(client_id.as_bytes());
    buf
}

fn print_usage() {
    println!(
        "HamLogPost UDP Replay Tool\n\
         Usage:\n\
         \tudp-replay                                         # 发送默认 ADIF UDP 到 127.0.0.1:2238\n\
         \tudp-replay -t 127.0.0.1:12060 -f fixtures/n1mm_contactinfo.xml\n\
         \tudp-replay -t 127.0.0.1:12060 -f fixtures/n1mm_radioinfo.xml\n\
         \tudp-replay --wsjtx-heartbeat                       # 发送 JTDX 心跳包到 127.0.0.1:2237"
    );
}

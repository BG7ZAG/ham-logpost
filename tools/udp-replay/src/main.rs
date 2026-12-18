use tokio::net::UdpSocket;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let target = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:2238".to_string());
    let payload = std::env::args().nth(2).unwrap_or_else(|| {
        "<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>081530<BAND:3>20M<MODE:3>FT8<RST_SENT:3>-10<RST_RCVD:3>-08<STATION_CALLSIGN:5>BG7ZA<EOR>".to_string()
    });

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let sent = socket.send_to(payload.as_bytes(), &target).await?;
    println!("sent {sent} bytes to {target}");
    Ok(())
}

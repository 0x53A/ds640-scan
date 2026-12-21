//! Sends only SSP (set scan parameters) with different resolutions and prints
//! the scanner's reply. No XSC is sent, so nothing is fed. Close the GUI first.
use brother_ds640::{ScanSettings, protocol as p};
use rusb::{Direction, Recipient, RequestType, request_type};
use std::time::Duration;

fn main() {
    let h = rusb::open_device_with_vid_pid(p::VENDOR_BROTHER, p::PRODUCT_DS640).expect("scanner not found");
    h.claim_interface(p::INTERFACE_SCANNER).expect("claim (is the GUI still running?)");
    let t = Duration::from_secs(3);
    let rt = request_type(Direction::In, RequestType::Vendor, Recipient::Device);
    let args: Vec<u32> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let dpis = if args.is_empty() { vec![100, 150, 200, 240, 300, 400, 600] } else { args };
    for dpi in dpis {
        let mut buf = [0u8; 255];
        h.read_control(rt, p::REQ_SESSION_OPEN, p::SESSION_VALUE, 0, &mut buf, t).expect("session open");
        let mut frame = p::set_scan_parameters_command(&ScanSettings::new().resolution(dpi));
        // Optional KEY=VALUE overrides via SSP_OVERRIDE="CLR=GRAY256,JSF=444".
        if let Ok(ov) = std::env::var("SSP_OVERRIDE") {
            frame.pop(); // 0x80 terminator
            let mut text = String::from_utf8(frame).unwrap();
            for kv in ov.split(',') {
                let key = kv.split('=').next().unwrap();
                let start = text.find(&format!("\n{key}=")).expect("unknown key") + 1;
                let end = start + text[start..].find('\n').unwrap();
                text.replace_range(start..end, kv);
            }
            frame = text.into_bytes();
            frame.push(0x80);
        }
        h.write_bulk(p::EP_OUT, &frame, t).expect("write");
        let mut reply = [0u8; 256];
        let n = h.read_bulk(p::EP_IN, &mut reply, t).expect("read");
        h.read_control(rt, p::REQ_SESSION_CLOSE, p::SESSION_VALUE, 0, &mut buf, t).expect("session close");
        let ok = p::is_ssp_ack(&reply[..n]);
        println!("{dpi:>4} dpi: {} {:02x?} {:?}", if ok { "OK  " } else { "REJ " }, &reply[..n.min(8)], String::from_utf8_lossy(&reply[..n]));
    }
}

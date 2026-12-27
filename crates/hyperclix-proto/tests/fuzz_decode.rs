use hyperclix_proto::messages::{
    auth::AuthFrame,
    calling::RelayFrame,
    clipboard::TopicAdvertisement,
    data::{DataFrame, NetworkingPayload},
    device::NetworkingMessage,
    express::{Event, decode_tcp},
    files::FilePacket,
    lyra::{LogicalBody, LogicalEnvelope, PhysicalFrame},
    media::MediaPacket,
    mirror::{FrameDecoder, decode_recent_apps, decode_relay_application},
    sdk::ChannelControl,
    upgrade::{UpgradeFrame, UpgradeOffer},
};
use hyperclix_proto::wire::unmesh;

fn corpus() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = Vec::new();
    for n in 0..=32 {
        v.push(vec![0; n]);
        v.push(vec![0xff; n]);
    }
    let seeds: Vec<Vec<u8>> = vec![
        vec![0x82, 0x58, 0, 8, 0, 0, 0, 1],
        vec![1, 1, 255, 255, 1, 2, 3, 4],
        vec![0x80 | 33, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        b"relay://ring:123/request?{}".to_vec(),
        vec![0x03, 0x00, 0x00, 0x00],
        vec![0x08, 0x01, 0x12, 0x00],
        vec![0x47; 188],
        (0..255).collect(),
    ];
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for seed in &seeds {
        v.push(seed.clone());
        for _ in 0..400 {
            let mut m = seed.clone();
            let ops = 1 + (next() % 6) as usize;
            for _ in 0..ops {
                match next() % 4 {
                    0 => {
                        let i = (next() as usize) % m.len().max(1);
                        if i < m.len() {
                            m[i] = next() as u8;
                        }
                    }
                    1 => {
                        let i = (next() as usize) % (m.len() + 1);
                        m.insert(i, next() as u8);
                    }
                    2 => {
                        if !m.is_empty() {
                            let i = (next() as usize) % m.len();
                            m.remove(i);
                        }
                    }
                    _ => m.truncate((next() as usize) % (m.len() + 1)),
                }
            }
            v.push(m);
        }
    }
    for _ in 0..2000 {
        let len = (next() % 300) as usize;
        let mut m = Vec::with_capacity(len);
        for _ in 0..len {
            m.push(next() as u8);
        }
        v.push(m);
    }
    v
}

#[test]
fn fuzz_all_decoders_no_panic() {
    let corpus = corpus();
    let key = [0x42u8; 16];
    for data in &corpus {
        let _ = unmesh(data);
        let _ = ChannelControl::decode(data);
        let _ = MediaPacket::decode(data);
        let _ = AuthFrame::decode(data);
        let _ = FilePacket::decode(data);
        let _ = TopicAdvertisement::decode(data);
        let _ = decode_tcp(&key, data);
        let _ = Event::decode(data);
        let _ = RelayFrame::decode(&String::from_utf8_lossy(data));
        let _ = LogicalBody::decode_inner(data);
        let _ = LogicalEnvelope::decode(data);
        let _ = PhysicalFrame::decode(data);
        let _ = NetworkingMessage::decode(data);
        let _ = UpgradeOffer::decode(data);
        let _ = UpgradeFrame::decode(data);
        let _ = DataFrame::decode(data);
        let _ = NetworkingPayload::decode(data);
        let _ = decode_recent_apps(data);
        let _ = decode_relay_application(data);
        let mut dec = FrameDecoder::default();
        let _ = dec.feed(data);
    }
}

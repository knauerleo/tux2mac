//! Wire protocol: Noise-encrypted frames over TCP, each carrying a batch of
//! input messages. Codes are Linux evdev codes; the receiver translates them.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const MAX_FRAME: usize = 65535;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    Ping,
    /// Input focus moves to the receiver.
    Enter,
    /// Input focus returns to the sender: release everything still held.
    Leave,
    Motion {
        dx: i32,
        dy: i32,
    },
    Button {
        code: u16,
        pressed: bool,
    },
    /// `state`: 0 = release, 1 = press, 2 = autorepeat (as in evdev).
    Key {
        code: u16,
        state: u8,
    },
    /// High-resolution wheel units, 120 per notch. Positive = up / right.
    Scroll {
        v: i32,
        h: i32,
    },
}

impl Msg {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Msg::Ping => out.push(0),
            Msg::Enter => out.push(1),
            Msg::Leave => out.push(2),
            Msg::Motion { dx, dy } => {
                out.push(3);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            Msg::Button { code, pressed } => {
                out.push(4);
                out.extend_from_slice(&code.to_le_bytes());
                out.push(pressed as u8);
            }
            Msg::Key { code, state } => {
                out.push(5);
                out.extend_from_slice(&code.to_le_bytes());
                out.push(state);
            }
            Msg::Scroll { v, h } => {
                out.push(6);
                out.extend_from_slice(&v.to_le_bytes());
                out.extend_from_slice(&h.to_le_bytes());
            }
        }
    }

    pub fn decode_all(mut buf: &[u8]) -> Result<Vec<Msg>> {
        fn take<const N: usize>(buf: &mut &[u8]) -> Result<[u8; N]> {
            if buf.len() < N {
                bail!("truncated message");
            }
            let (head, rest) = buf.split_at(N);
            *buf = rest;
            Ok(head.try_into().unwrap())
        }
        let mut msgs = Vec::new();
        while let Some((&tag, rest)) = buf.split_first() {
            buf = rest;
            msgs.push(match tag {
                0 => Msg::Ping,
                1 => Msg::Enter,
                2 => Msg::Leave,
                3 => Msg::Motion {
                    dx: i32::from_le_bytes(take(&mut buf)?),
                    dy: i32::from_le_bytes(take(&mut buf)?),
                },
                4 => Msg::Button {
                    code: u16::from_le_bytes(take(&mut buf)?),
                    pressed: take::<1>(&mut buf)?[0] != 0,
                },
                5 => Msg::Key {
                    code: u16::from_le_bytes(take(&mut buf)?),
                    state: take::<1>(&mut buf)?[0],
                },
                6 => Msg::Scroll {
                    v: i32::from_le_bytes(take(&mut buf)?),
                    h: i32::from_le_bytes(take(&mut buf)?),
                },
                t => bail!("unknown message tag {t}"),
            });
        }
        Ok(msgs)
    }
}

pub fn load_key(path: &Path) -> Result<[u8; 32]> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    let text = text.trim();
    if text.len() != 64 {
        bail!("key file must contain 64 hex characters");
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).context("key file is not hex")?;
    }
    Ok(key)
}

pub fn generate_key() -> Result<String> {
    let mut key = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    Ok(key.iter().map(|b| format!("{b:02x}")).collect())
}

/// What a connection carries; sent inside the (encrypted) first handshake
/// message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Keyboard and mouse, PC → Mac only. Kept separate so a file transfer
    /// can never delay input.
    Input = 0,
    /// Clipboard and files, both directions.
    Data = 1,
}

/// An established, encrypted connection.
pub struct Conn {
    stream: TcpStream,
    noise: Arc<snow::StatelessTransportState>,
    send_nonce: u64,
    recv_nonce: u64,
    buf: Vec<u8>,
}

fn write_frame(stream: &mut TcpStream, data: &[u8]) -> Result<()> {
    let mut frame = Vec::with_capacity(2 + data.len());
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame)?;
    Ok(())
}

fn read_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    buf.resize(u16::from_be_bytes(len) as usize, 0);
    stream.read_exact(buf)?;
    Ok(())
}

impl Conn {
    /// Sender side: initiates the Noise handshake.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn connect(mut stream: TcpStream, psk: &[u8; 32], channel: Channel) -> Result<Conn> {
        stream.set_nodelay(true)?;
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .psk(0, psk)?
            .build_initiator()?;
        let mut buf = vec![0u8; MAX_FRAME];
        let n = hs.write_message(&[channel as u8], &mut buf)?;
        write_frame(&mut stream, &buf[..n])?;
        let mut msg = Vec::new();
        read_frame(&mut stream, &mut msg)?;
        hs.read_message(&msg, &mut buf)
            .context("handshake failed (different key on the other side?)")?;
        Ok(Conn::new(stream, hs.into_stateless_transport_mode()?, buf))
    }

    /// Receiver side: answers the Noise handshake.
    pub fn accept(mut stream: TcpStream, psk: &[u8; 32]) -> Result<(Conn, Channel)> {
        stream.set_nodelay(true)?;
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .psk(0, psk)?
            .build_responder()?;
        let mut buf = vec![0u8; MAX_FRAME];
        let mut msg = Vec::new();
        read_frame(&mut stream, &mut msg)?;
        let n = hs
            .read_message(&msg, &mut buf)
            .context("handshake failed (different key on the other side?)")?;
        let channel = match buf[..n] {
            [0] => Channel::Input,
            [1] => Channel::Data,
            _ => bail!("unknown channel (sender is a different tux2mac version?)"),
        };
        let n = hs.write_message(&[], &mut buf)?;
        write_frame(&mut stream, &buf[..n])?;
        Ok((Conn::new(stream, hs.into_stateless_transport_mode()?, buf), channel))
    }

    fn new(stream: TcpStream, noise: snow::StatelessTransportState, buf: Vec<u8>) -> Conn {
        Conn { stream, noise: Arc::new(noise), send_nonce: 0, recv_nonce: 0, buf }
    }

    /// Splits into independent reading and writing halves, for use from two
    /// threads. Each direction keeps its own nonce counter.
    pub fn split(self) -> Result<(Conn, Conn)> {
        let reader = Conn {
            stream: self.stream.try_clone()?,
            noise: self.noise.clone(),
            send_nonce: u64::MAX,
            recv_nonce: self.recv_nonce,
            buf: vec![0u8; MAX_FRAME],
        };
        let writer = Conn { recv_nonce: u64::MAX, ..self };
        Ok((reader, writer))
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> Result<()> {
        Ok(self.stream.set_read_timeout(t)?)
    }

    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    pub fn send_raw(&mut self, plain: &[u8]) -> Result<()> {
        let n = self.noise.write_message(self.send_nonce, plain, &mut self.buf)?;
        self.send_nonce += 1;
        write_frame(&mut self.stream, &self.buf[..n])
    }

    pub fn recv_raw(&mut self) -> Result<&[u8]> {
        let mut frame = Vec::new();
        read_frame(&mut self.stream, &mut frame)?;
        let n = self.noise.read_message(self.recv_nonce, &frame, &mut self.buf)?;
        self.recv_nonce += 1;
        Ok(&self.buf[..n])
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn send(&mut self, msgs: &[Msg]) -> Result<()> {
        let mut plain = Vec::with_capacity(msgs.len() * 9);
        for m in msgs {
            m.encode(&mut plain);
        }
        self.send_raw(&plain)
    }

    pub fn recv(&mut self) -> Result<Vec<Msg>> {
        Msg::decode_all(self.recv_raw()?)
    }
}

/// Largest payload of one data frame (Noise caps messages at 64 KiB).
pub const CHUNK_SIZE: usize = 60 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobKind {
    ClipText = 0,
    ClipPng = 1,
    File = 2,
}

/// Messages on the data channel. Blobs (clipboard contents, files) are sent
/// as Start, any number of Chunks, then End.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataMsg {
    Ping,
    Start { id: u32, kind: BlobKind, size: u64, name: String },
    Chunk { id: u32, data: Vec<u8> },
    End { id: u32 },
    /// The PC turned clipboard sync on or off.
    ClipboardSync(bool),
}

impl DataMsg {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            DataMsg::Ping => out.push(0),
            DataMsg::Start { id, kind, size, name } => {
                out.push(1);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(*kind as u8);
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(name.as_bytes());
            }
            DataMsg::Chunk { id, data } => {
                out.push(2);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(data);
            }
            DataMsg::End { id } => {
                out.push(3);
                out.extend_from_slice(&id.to_le_bytes());
            }
            DataMsg::ClipboardSync(on) => {
                out.push(4);
                out.push(*on as u8);
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<DataMsg> {
        let id = |b: &[u8]| -> Result<u32> {
            Ok(u32::from_le_bytes(b.get(1..5).context("truncated")?.try_into()?))
        };
        Ok(match buf.first() {
            Some(0) => DataMsg::Ping,
            Some(1) => DataMsg::Start {
                id: id(buf)?,
                kind: match buf.get(5) {
                    Some(0) => BlobKind::ClipText,
                    Some(1) => BlobKind::ClipPng,
                    Some(2) => BlobKind::File,
                    _ => bail!("unknown blob kind"),
                },
                size: u64::from_le_bytes(buf.get(6..14).context("truncated")?.try_into()?),
                name: String::from_utf8(buf[14..].to_vec())?,
            },
            Some(2) => DataMsg::Chunk { id: id(buf)?, data: buf[5..].to_vec() },
            Some(3) => DataMsg::End { id: id(buf)? },
            Some(4) => DataMsg::ClipboardSync(buf.get(1) == Some(&1)),
            _ => bail!("unknown data message"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn roundtrip_over_tcp() {
        let key = [7u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let (mut conn, ch) = Conn::accept(s, &key).unwrap();
            assert_eq!(ch, Channel::Input);
            conn.recv().unwrap()
        });
        let mut conn =
            Conn::connect(TcpStream::connect(addr).unwrap(), &key, Channel::Input).unwrap();
        let msgs = vec![
            Msg::Enter,
            Msg::Motion { dx: -3, dy: 70000 },
            Msg::Button {
                code: 0x110,
                pressed: true,
            },
            Msg::Key { code: 30, state: 2 },
            Msg::Scroll { v: -120, h: 15 },
            Msg::Leave,
            Msg::Ping,
        ];
        conn.send(&msgs).unwrap();
        assert_eq!(server.join().unwrap(), msgs);
    }

    #[test]
    fn wrong_key_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Conn::accept(s, &[1u8; 32]).is_err()
        });
        let _ = Conn::connect(TcpStream::connect(addr).unwrap(), &[2u8; 32], Channel::Input);
        assert!(server.join().unwrap());
    }

    #[test]
    fn split_full_duplex_data() {
        let key = [9u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let (conn, ch) = Conn::accept(s, &key).unwrap();
            assert_eq!(ch, Channel::Data);
            let (mut r, mut w) = conn.split().unwrap();
            // Echo three messages back.
            for _ in 0..3 {
                let m = DataMsg::decode(r.recv_raw().unwrap()).unwrap();
                w.send_raw(&m.encode()).unwrap();
            }
        });
        let conn = Conn::connect(TcpStream::connect(addr).unwrap(), &key, Channel::Data).unwrap();
        let (mut r, mut w) = conn.split().unwrap();
        let msgs = vec![
            DataMsg::Start { id: 7, kind: BlobKind::File, size: 1 << 40, name: "a/ä.txt".into() },
            DataMsg::Chunk { id: 7, data: vec![0xAB; CHUNK_SIZE] },
            DataMsg::ClipboardSync(true),
        ];
        for m in &msgs {
            w.send_raw(&m.encode()).unwrap();
        }
        for m in &msgs {
            assert_eq!(&DataMsg::decode(r.recv_raw().unwrap()).unwrap(), m);
        }
        server.join().unwrap();
    }
}

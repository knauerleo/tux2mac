//! Wire protocol: Noise-encrypted frames over TCP, each carrying a batch of
//! input messages. Codes are Linux evdev codes; the receiver translates them.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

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

/// An established, encrypted connection.
pub struct Conn {
    stream: TcpStream,
    noise: snow::TransportState,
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
    pub fn connect(mut stream: TcpStream, psk: &[u8; 32]) -> Result<Conn> {
        stream.set_nodelay(true)?;
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .psk(0, psk)?
            .build_initiator()?;
        let mut buf = vec![0u8; MAX_FRAME];
        let n = hs.write_message(&[], &mut buf)?;
        write_frame(&mut stream, &buf[..n])?;
        let mut msg = Vec::new();
        read_frame(&mut stream, &mut msg)?;
        hs.read_message(&msg, &mut buf)
            .context("handshake failed (different key on the other side?)")?;
        Ok(Conn {
            stream,
            noise: hs.into_transport_mode()?,
            buf,
        })
    }

    /// Receiver side: answers the Noise handshake.
    pub fn accept(mut stream: TcpStream, psk: &[u8; 32]) -> Result<Conn> {
        stream.set_nodelay(true)?;
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .psk(0, psk)?
            .build_responder()?;
        let mut buf = vec![0u8; MAX_FRAME];
        let mut msg = Vec::new();
        read_frame(&mut stream, &mut msg)?;
        hs.read_message(&msg, &mut buf)
            .context("handshake failed (different key on the other side?)")?;
        let n = hs.write_message(&[], &mut buf)?;
        write_frame(&mut stream, &buf[..n])?;
        Ok(Conn {
            stream,
            noise: hs.into_transport_mode()?,
            buf,
        })
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn send(&mut self, msgs: &[Msg]) -> Result<()> {
        let mut plain = Vec::with_capacity(msgs.len() * 9);
        for m in msgs {
            m.encode(&mut plain);
        }
        let n = self.noise.write_message(&plain, &mut self.buf)?;
        write_frame(&mut self.stream, &self.buf[..n])
    }

    pub fn recv(&mut self) -> Result<Vec<Msg>> {
        let mut frame = Vec::new();
        read_frame(&mut self.stream, &mut frame)?;
        let n = self.noise.read_message(&frame, &mut self.buf)?;
        Msg::decode_all(&self.buf[..n])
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
            let mut conn = Conn::accept(s, &key).unwrap();
            conn.recv().unwrap()
        });
        let mut conn = Conn::connect(TcpStream::connect(addr).unwrap(), &key).unwrap();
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
        let _ = Conn::connect(TcpStream::connect(addr).unwrap(), &[2u8; 32]);
        assert!(server.join().unwrap());
    }
}

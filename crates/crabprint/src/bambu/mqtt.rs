//! As much of MQTT 3.1.1 as a printer needs. Nothing is ever sent again by itself, as other clients do after a lost
//! connection: that could start a print twice.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Stream;
use crate::{Error, Result};

/// A whole status is some tens of kilobytes. It keeps a stranger from filling the memory.
const LARGEST: usize = 4 << 20;

/// In seconds. The printer lets go of a connection that is silent for longer.
const KEEP_ALIVE: u16 = 600;

const CONNECT: u8 = 0x10;
const CONNECTED: u8 = 0x20;
const PUBLISH: u8 = 0x30;
const SUBSCRIBE: u8 = 0x82;
const SUBSCRIBED: u8 = 0x90;
const PING: u8 = 0xc0;
const PONG: u8 = 0xd0;

pub enum Packet {
    Message(Vec<u8>),
    Pong,
    Other,
}

pub struct Mqtt {
    stream: Stream,
    buffer: Vec<u8>,
}

impl Mqtt {
    pub async fn sign_in(stream: Stream, client: &str, user: &str, password: &str) -> Result<Self> {
        let mut mqtt = Self { stream, buffer: vec![] };

        let mut body = vec![];
        put(&mut body, b"MQTT")?;

        // Version 4 is 3.1.1. The flags say that there is a user, a password, and nothing to remember.
        body.extend([4, 0b1100_0010]);
        body.extend(KEEP_ALIVE.to_be_bytes());

        for text in [client, user, password] {
            put(&mut body, text.as_bytes())?;
        }

        mqtt.send(CONNECT, &body).await?;

        match mqtt.packet().await? {
            (CONNECTED, answer) => match answer.get(1) {
                Some(0) => Ok(mqtt),
                Some(4 | 5) => Err(Error::Key),
                _ => Err(Error::Unexpected("it lets nobody in".into())),
            },
            _ => Err(Error::Unexpected("it does not speak MQTT".into())),
        }
    }

    pub async fn subscribe(&mut self, topic: &str) -> Result<()> {
        // A number for this request, which is the only one.
        let mut body = vec![0, 1];
        put(&mut body, topic.as_bytes())?;
        body.push(0);

        self.send(SUBSCRIBE, &body).await?;

        loop {
            // The printer may already tell how it is doing.
            match self.packet().await? {
                (SUBSCRIBED, answer) if answer.get(2).is_some_and(|code| *code < 0x80) => return Ok(()),
                (SUBSCRIBED, _) => return Err(Error::Unexpected("it does not tell how it is doing".into())),
                _ => {}
            }
        }
    }

    pub async fn publish(&mut self, topic: &str, message: &[u8]) -> Result<()> {
        let mut body = vec![];
        put(&mut body, topic.as_bytes())?;
        body.extend(message);

        self.send(PUBLISH, &body).await
    }

    pub async fn ping(&mut self) -> Result<()> {
        self.send(PING, &[]).await
    }

    pub async fn next(&mut self) -> Result<Packet> {
        let (kind, body) = self.packet().await?;

        Ok(match kind & 0xf0 {
            PUBLISH => {
                let has_number = kind & 0b0110 != 0;
                let topic = body.first_chunk().map(|size| u16::from_be_bytes(*size) as usize);
                let start = topic.map(|size| 2 + size + if has_number { 2 } else { 0 });

                match start.and_then(|start| body.get(start..)) {
                    Some(message) => Packet::Message(message.to_vec()),
                    None => return Err(broken()),
                }
            }
            PONG => Packet::Pong,
            _ => Packet::Other,
        })
    }

    async fn send(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        let mut packet = vec![kind];
        let mut size = body.len();

        // Seven bits at a time, and the eighth says whether there is more.
        loop {
            let low = (size % 128) as u8;
            size /= 128;
            packet.push(if size > 0 { low | 0x80 } else { low });

            if size == 0 {
                break;
            }
        }

        packet.extend(body);
        self.stream.write_all(&packet).await.map_err(super::lost)?;

        self.stream.flush().await.map_err(super::lost)
    }

    async fn packet(&mut self) -> Result<(u8, Vec<u8>)> {
        loop {
            if let Some((start, size)) = measure(&self.buffer)?
                && self.buffer.len() >= start + size
            {
                let kind = self.buffer[0];
                let body = self.buffer[start..start + size].to_vec();
                self.buffer.drain(..start + size);

                return Ok((kind, body));
            }

            if self.stream.read_buf(&mut self.buffer).await.map_err(super::lost)? == 0 {
                return Err(Error::NoAnswer("the printer closed the connection".into()));
            }
        }
    }
}

/// Where a packet's content starts and its size, when that much has arrived.
fn measure(buffer: &[u8]) -> Result<Option<(usize, usize)>> {
    let mut size = 0;

    for (place, byte) in buffer.iter().skip(1).take(4).enumerate() {
        size |= usize::from(byte & 0x7f) << (7 * place);

        if byte & 0x80 == 0 {
            return if size > LARGEST { Err(broken()) } else { Ok(Some((place + 2, size))) };
        }
    }

    if buffer.len() >= 5 { Err(broken()) } else { Ok(None) }
}

fn put(body: &mut Vec<u8>, text: &[u8]) -> Result<()> {
    let size = u16::try_from(text.len()).map_err(|_| Error::Setup("the access code is too long".into()))?;
    body.extend(size.to_be_bytes());
    body.extend(text);

    Ok(())
}

fn broken() -> Error {
    Error::Unexpected("its MQTT can't be read".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_packets() {
        assert_eq!(measure(&[]).unwrap(), None);
        assert_eq!(measure(&[PUBLISH]).unwrap(), None);
        assert_eq!(measure(&[PUBLISH, 0x80]).unwrap(), None);
        assert_eq!(measure(&[PONG, 0]).unwrap(), Some((2, 0)));
        assert_eq!(measure(&[PUBLISH, 127]).unwrap(), Some((2, 127)));
        assert_eq!(measure(&[PUBLISH, 0xc1, 0x02]).unwrap(), Some((3, 321)));
        assert!(measure(&[PUBLISH, 0xff, 0xff, 0xff, 0x7f]).is_err(), "too large");
        assert!(measure(&[PUBLISH, 0xff, 0xff, 0xff, 0xff]).is_err(), "no end");
    }
}

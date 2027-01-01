//! As much of FTP over TLS as it takes to put a file on a printer.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::{Access, Stream, lost};
use crate::upload::Pieces;
use crate::{Error, Result};

const LARGEST_REPLY: usize = 64 << 10;

pub struct Ftp<'a> {
    access: &'a Access,
    stream: Stream,
    buffer: Vec<u8>,
}

struct Reply {
    code: u16,
    text: String,
}

impl Reply {
    fn refused(self) -> Error {
        Error::Refused { status: self.code, message: self.text }
    }
}

impl<'a> Ftp<'a> {
    pub async fn sign_in(access: &'a Access) -> Result<Self> {
        let stream = access.connect(access.ports.1, &access.files).await?;
        let mut ftp = Self { access, stream, buffer: vec![] };

        ftp.reply(access.patience).await?;
        ftp.command(&format!("USER {}", super::USER)).await?;

        if ftp.command(&format!("PASS {}", access.code)).await?.code != 230 {
            return Err(Error::Key);
        }

        for command in ["PBSZ 0", "PROT P", "TYPE I"] {
            let reply = ftp.command(command).await?;

            if reply.code != 200 {
                return Err(reply.refused());
            }
        }

        Ok(ftp)
    }

    /// How large a file is: nothing when the printer does not tell, and an error when it is not there.
    pub async fn size(&mut self, path: &str) -> Result<Option<u64>> {
        let reply = self.command(&format!("SIZE {path}")).await?;

        match reply.code {
            213 => Ok(reply.text.trim().parse().ok()),
            550 => Err(Error::Missing),
            _ => Ok(None),
        }
    }

    pub async fn store(&mut self, path: &str, mut pieces: Pieces) -> Result<()> {
        let reply = self.command("PASV").await?;
        let Some(port) = passive_port(&reply) else { return Err(reply.refused()) };

        // To the printer itself, whatever address it names, so that the file goes nowhere else.
        let socket = self.access.socket(port).await?;
        let reply = self.command(&format!("STOR {path}")).await?;

        if !matches!(reply.code, 125 | 150) {
            return Err(reply.refused());
        }

        let mut data = self.access.secure(socket, &self.access.files).await?;
        let stalled = |_| Error::NoAnswer("the upload stopped moving".into());

        while let Some(piece) = pieces.next().await.map_err(Error::File)? {
            timeout(crate::upload::STALLED, data.write_all(&piece)).await.map_err(stalled)?.map_err(lost)?;
        }

        // This tells that the file is complete. The printer does not say goodbye in the same way, so don't wait for it.
        timeout(crate::upload::STALLED, data.shutdown()).await.map_err(stalled)?.map_err(lost)?;
        drop(data);

        let reply = self.reply(crate::upload::STALLED).await?;

        // Some printers complain about how the connection ended, also when they have the whole file.
        let complains = reply.code == 426;

        if !complains && !matches!(reply.code, 226 | 250) {
            return Err(reply.refused());
        }

        match self.size(path).await? {
            Some(size) if size == pieces.size => Ok(()),
            None if !complains => Ok(()),
            _ => Err(Error::NoAnswer("the file did not arrive whole".into())),
        }
    }

    /// It deletes files alone: folders have a command of their own.
    pub async fn delete(&mut self, path: &str) -> Result<()> {
        // Here the printer's answer has the same number for a file that is not there and for one that has to stay.
        self.size(path).await?;

        let reply = self.command(&format!("DELE {path}")).await?;

        if reply.code == 250 { Ok(()) } else { Err(reply.refused()) }
    }

    async fn command(&mut self, command: &str) -> Result<Reply> {
        if command.contains(|c: char| c.is_control()) {
            return Err(Error::Setup("the file's name or the access code has a character that can't be sent".into()));
        }

        self.stream.write_all(format!("{command}\r\n").as_bytes()).await.map_err(lost)?;
        self.stream.flush().await.map_err(lost)?;

        self.reply(self.access.patience).await
    }

    async fn reply(&mut self, patience: Duration) -> Result<Reply> {
        timeout(patience, self.read_reply()).await.map_err(super::too_long)?
    }

    /// The last line of a reply has a space after its number. Those before it have a dash, or no number.
    async fn read_reply(&mut self) -> Result<Reply> {
        loop {
            while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);

                if let Some((code, text)) = line.trim_end().split_once(' ')
                    && code.len() == 3
                    && let Ok(code) = code.parse()
                {
                    return Ok(Reply { code, text: text.into() });
                }
            }

            if self.buffer.len() > LARGEST_REPLY {
                return Err(Error::Unexpected("its FTP can't be read".into()));
            }

            if self.stream.read_buf(&mut self.buffer).await.map_err(lost)? == 0 {
                return Err(Error::NoAnswer("the printer closed the connection".into()));
            }
        }
    }
}

/// From "Entering Passive Mode (192,168,1,50,195,80)".
fn passive_port(reply: &Reply) -> Option<u16> {
    let inner = reply.text.split_once('(')?.1.split_once(')')?.0;
    let numbers: Vec<u8> = inner.split(',').map(|number| number.trim().parse().ok()).collect::<Option<_>>()?;

    match numbers[..] {
        [_, _, _, _, high, low] if reply.code == 227 => Some(u16::from_be_bytes([high, low])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_port() {
        let port = |code, text: &str| passive_port(&Reply { code, text: text.into() });

        assert_eq!(port(227, "Entering Passive Mode (192,168,1,50,195,80)."), Some(50_000));
        assert_eq!(port(227, "Entering Passive Mode (192,168,1,50,195)"), None);
        assert_eq!(port(227, "Entering Passive Mode (192,168,1,50,999,80)"), None);
        assert_eq!(port(500, "(1,2,3,4,5,6)"), None);
    }
}

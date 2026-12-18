//! Just enough of a WebSocket client to read what ComfyUI says on `/ws` while it generates:
//! text messages in, pongs out. No extensions, no TLS (ComfyUI is on this machine).

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct Ws {
    s: TcpStream,
}

const MAX_TEXT: u64 = 16 << 20;

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

impl Ws {
    pub fn connect(host: &str, port: u16, path: &str, timeout: Duration) -> io::Result<Ws> {
        let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| bad("no address"))?;
        let mut s = TcpStream::connect_timeout(&addr, timeout)?;
        s.set_read_timeout(Some(timeout))?;
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).map_err(|_| bad("no randomness"))?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            base64(&key)
        )?;
        // The answer's head, byte by byte so nothing after it is swallowed.
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 16 << 10 {
                return Err(bad("answer too long"));
            }
            s.read_exact(&mut b)?;
            head.push(b[0]);
        }
        let first = head.split(|&c| c == b'\n').next().unwrap_or_default();
        if !String::from_utf8_lossy(first).contains(" 101") {
            return Err(bad(&String::from_utf8_lossy(first)));
        }
        s.set_read_timeout(None)?;
        Ok(Ws { s })
    }

    /// The next text message; None when the server closed. Binary messages (previews) are skipped.
    pub fn next_text(&mut self) -> io::Result<Option<String>> {
        let mut text: Vec<u8> = Vec::new();
        let mut in_text = false;
        loop {
            let mut h = [0u8; 2];
            if let Err(e) = self.s.read_exact(&mut h) {
                return if e.kind() == io::ErrorKind::UnexpectedEof { Ok(None) } else { Err(e) };
            }
            let (fin, op, masked) = (h[0] & 0x80 != 0, h[0] & 0x0f, h[1] & 0x80 != 0);
            let mut len = (h[1] & 0x7f) as u64;
            if len == 126 {
                let mut l = [0u8; 2];
                self.s.read_exact(&mut l)?;
                len = u16::from_be_bytes(l) as u64;
            } else if len == 127 {
                let mut l = [0u8; 8];
                self.s.read_exact(&mut l)?;
                len = u64::from_be_bytes(l);
            }
            let mut mask = [0u8; 4];
            if masked {
                self.s.read_exact(&mut mask)?;
            }
            let keep = op == 1 || (op == 0 && in_text) || op == 9;
            if !keep {
                io::copy(&mut (&self.s).take(len), &mut io::sink())?;
                if op == 8 {
                    return Ok(None);
                }
                continue;
            }
            if text.len() as u64 + len > MAX_TEXT {
                return Err(bad("message too long"));
            }
            let mut data = vec![0u8; len as usize];
            self.s.read_exact(&mut data)?;
            if masked {
                for (i, d) in data.iter_mut().enumerate() {
                    *d ^= mask[i % 4];
                }
            }
            if op == 9 {
                self.send(10, &data)?;
                continue;
            }
            text.extend_from_slice(&data);
            in_text = true;
            if fin {
                return Ok(Some(String::from_utf8_lossy(&text).into_owned()));
            }
        }
    }

    /// One frame from the client, which must mask it.
    fn send(&mut self, op: u8, data: &[u8]) -> io::Result<()> {
        let mut f = vec![0x80 | op];
        match data.len() {
            n if n < 126 => f.push(0x80 | n as u8),
            n if n <= 0xffff => {
                f.push(0x80 | 126);
                f.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                f.push(0x80 | 127);
                f.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mut mask = [0u8; 4];
        getrandom::fill(&mut mask).map_err(|_| bad("no randomness"))?;
        f.extend_from_slice(&mask);
        f.extend(data.iter().enumerate().map(|(i, d)| d ^ mask[i % 4]));
        self.s.write_all(&f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn reads_text_skips_binary_and_ends_on_close() {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let mut got = Vec::new();
            while !got.ends_with(b"\r\n\r\n") {
                let n = c.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            c.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").unwrap();
            c.write_all(&[0x82, 3, 1, 2, 3]).unwrap(); // binary, skipped
            c.write_all(&[0x01, 2, b'h', b'e']).unwrap(); // text, in two pieces
            c.write_all(&[0x80, 3, b'l', b'l', b'o']).unwrap();
            c.write_all(&[0x88, 0]).unwrap(); // close
        });
        let mut ws = Ws::connect("127.0.0.1", port, "/ws", Duration::from_secs(5)).unwrap();
        assert_eq!(ws.next_text().unwrap().as_deref(), Some("hello"));
        assert_eq!(ws.next_text().unwrap(), None);
        server.join().unwrap();
    }
}

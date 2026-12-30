use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::{Buf, BytesMut};

pub const DEVICE_NAME_LEN: usize = 64;
pub const CODEC_H264: u32 = 0x6832_3634;
pub const PACKET_FLAG_SESSION: u64 = 1 << 63;
pub const PACKET_FLAG_CONFIG: u64 = 1 << 62;
pub const PACKET_FLAG_KEY_FRAME: u64 = 1 << 61;
pub const PTS_MASK: u64 = (1 << 61) - 1;

#[derive(Debug, Clone)]
pub struct VideoPacket {
    pub config: bool,
    pub key_frame: bool,
    pub pts_us: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionMeta {
    pub width: u32,
    pub height: u32,
}

pub fn read_device_name(reader: &mut impl Read) -> Result<String> {
    let mut buf = [0u8; DEVICE_NAME_LEN];
    reader.read_exact(&mut buf).context("读取设备名失败")?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(DEVICE_NAME_LEN);
    Ok(String::from_utf8_lossy(&buf[..end]).trim().to_string())
}

pub fn read_codec_id(reader: &mut impl Read) -> Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf).context("读取视频编码失败")?;
    Ok(u32::from_be_bytes(buf))
}

pub enum VideoMessage {
    Session(SessionMeta),
    Packet(VideoPacket),
}

pub struct VideoStream {
    stream: TcpStream,
    buf: BytesMut,
    read_tmp: Vec<u8>,
}

impl VideoStream {
    pub fn new(stream: TcpStream) -> Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(Self {
            stream,
            buf: BytesMut::with_capacity(256 * 1024),
            read_tmp: vec![0u8; 64 * 1024],
        })
    }

    pub fn try_clone_shutdown(&self) -> io::Result<TcpStream> {
        self.stream.try_clone()
    }

    fn parse_buffered(&mut self) -> Result<Option<VideoMessage>> {
        if self.buf.len() < 12 {
            return Ok(None);
        }
        let pts_flags = u64::from_be_bytes(self.buf[0..8].try_into().unwrap());
        if pts_flags & PACKET_FLAG_SESSION != 0 {
            let width = u32::from_be_bytes(self.buf[4..8].try_into().unwrap());
            let height = u32::from_be_bytes(self.buf[8..12].try_into().unwrap());
            self.buf.advance(12);
            return Ok(Some(VideoMessage::Session(SessionMeta { width, height })));
        }
        let size = u32::from_be_bytes(self.buf[8..12].try_into().unwrap()) as usize;
        if size == 0 || size > 8 * 1024 * 1024 {
            bail!("非法视频包大小: {size}");
        }
        if self.buf.len() < 12 + size {
            return Ok(None);
        }
        self.buf.advance(12);
        let data = self.buf.split_to(size).to_vec();
        Ok(Some(VideoMessage::Packet(VideoPacket {
            config: pts_flags & PACKET_FLAG_CONFIG != 0,
            key_frame: pts_flags & PACKET_FLAG_KEY_FRAME != 0,
            pts_us: pts_flags & PTS_MASK,
            data,
        })))
    }

    /// Blocking read with a short socket timeout (returns Ok(None) on timeout so caller can check stop).
    pub fn read_message_blocking(&mut self) -> Result<Option<VideoMessage>> {
        if let Some(msg) = self.parse_buffered()? {
            return Ok(Some(msg));
        }
        loop {
            match self.stream.read(&mut self.read_tmp) {
                Ok(0) => bail!("视频流已结束"),
                Ok(n) => {
                    self.buf.extend_from_slice(&self.read_tmp[..n]);
                    if let Some(msg) = self.parse_buffered()? {
                        return Ok(Some(msg));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    return Ok(None);
                }
                Err(err) => return Err(err).context("读取视频流失败"),
            }
        }
    }
}

pub fn write_all(writer: &mut impl Write, data: &[u8]) -> Result<()> {
    writer.write_all(data)?;
    writer.flush()?;
    Ok(())
}

use std::io::{self, Read, Write};
use std::net::TcpStream;

use anyhow::{Context, Result, bail};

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
    buf: Vec<u8>,
}

impl VideoStream {
    pub fn new(stream: TcpStream) -> Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_read_timeout(None)?;
        Ok(Self {
            stream,
            buf: Vec::with_capacity(64 * 1024),
        })
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut tmp = [0u8; 64 * 1024];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "视频流已结束"));
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            }
        }
    }

    pub fn try_read_message(&mut self) -> Result<Option<VideoMessage>> {
        self.fill().context("读取视频流失败")?;
        if self.buf.len() < 12 {
            return Ok(None);
        }
        let pts_flags = u64::from_be_bytes(self.buf[0..8].try_into().unwrap());
        if pts_flags & PACKET_FLAG_SESSION != 0 {
            let width = u32::from_be_bytes(self.buf[4..8].try_into().unwrap());
            let height = u32::from_be_bytes(self.buf[8..12].try_into().unwrap());
            self.buf.drain(..12);
            return Ok(Some(VideoMessage::Session(SessionMeta { width, height })));
        }
        let size = u32::from_be_bytes(self.buf[8..12].try_into().unwrap()) as usize;
        if size == 0 || size > 8 * 1024 * 1024 {
            bail!("非法视频包大小: {size}");
        }
        if self.buf.len() < 12 + size {
            return Ok(None);
        }
        let data = self.buf[12..12 + size].to_vec();
        self.buf.drain(..12 + size);
        Ok(Some(VideoMessage::Packet(VideoPacket {
            config: pts_flags & PACKET_FLAG_CONFIG != 0,
            key_frame: pts_flags & PACKET_FLAG_KEY_FRAME != 0,
            pts_us: pts_flags & PTS_MASK,
            data,
        })))
    }
}

pub fn write_all(writer: &mut impl Write, data: &[u8]) -> Result<()> {
    writer.write_all(data)?;
    writer.flush()?;
    Ok(())
}

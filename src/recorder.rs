use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Local;

use crate::h264;
use crate::paths::{ensure_dir, movies_dir};

pub struct Recorder {
    path: PathBuf,
    file: BufWriter<File>,
    written: u64,
    sps: Vec<u8>,
    pps: Vec<u8>,
    width: u32,
    height: u32,
    samples: Vec<Sample>,
    mdat_start: u64,
    started: bool,
    avcc_buf: Vec<u8>,
}

struct Sample {
    offset: u64,
    size: u32,
    pts_us: u64,
    key: bool,
}

impl Recorder {
    pub fn start(device_name: &str) -> Result<Self> {
        ensure_dir(&movies_dir())?;
        let stamp = Local::now().format("%Y%m%d-%H%M%S");
        let safe = sanitize(device_name);
        let mut path = movies_dir().join(format!("{safe}-{stamp}.mp4"));
        let mut n = 2;
        while path.exists() {
            path = movies_dir().join(format!("{safe}-{stamp}-{n}.mp4"));
            n += 1;
        }
        let file = File::create(&path).with_context(|| format!("无法创建 {}", path.display()))?;
        Ok(Self {
            path,
            file: BufWriter::with_capacity(256 * 1024, file),
            written: 0,
            sps: Vec::new(),
            pps: Vec::new(),
            width: 0,
            height: 0,
            samples: Vec::new(),
            mdat_start: 0,
            started: false,
            avcc_buf: Vec::with_capacity(64 * 1024),
        })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn set_config(&mut self, data: &[u8], width: u32, height: u32) {
        let (sps, pps) = h264::extract_sps_pps(data);
        if let Some(sps) = sps {
            self.sps = sps;
        }
        if let Some(pps) = pps {
            self.pps = pps;
        }
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
    }

    pub fn set_sps_pps(&mut self, sps: Vec<u8>, pps: Vec<u8>, width: u32, height: u32) {
        if !sps.is_empty() {
            self.sps = sps;
        }
        if !pps.is_empty() {
            self.pps = pps;
        }
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
    }

    pub fn push_packet(&mut self, data: &[u8], pts_us: u64, key: bool) -> Result<()> {
        if self.sps.is_empty() || self.pps.is_empty() {
            return Ok(());
        }
        if !self.started {
            self.write_header()?;
            self.started = true;
        }
        if !h264::write_sample_avcc(data, &mut self.avcc_buf) {
            return Ok(());
        }
        let offset = self.written;
        self.file.write_all(&self.avcc_buf)?;
        self.written += self.avcc_buf.len() as u64;
        self.samples.push(Sample {
            offset,
            size: self.avcc_buf.len() as u32,
            pts_us,
            key,
        });
        Ok(())
    }

    /// Fast path for data that is already AVCC length-prefixed (e.g. VideoToolbox encoder output).
    pub fn push_avcc_packet(&mut self, avcc: &[u8], pts_us: u64, key: bool) -> Result<()> {
        if self.sps.is_empty() || self.pps.is_empty() || avcc.is_empty() {
            return Ok(());
        }
        if !self.started {
            self.write_header()?;
            self.started = true;
        }
        let offset = self.written;
        self.file.write_all(avcc)?;
        self.written += avcc.len() as u64;
        self.samples.push(Sample {
            offset,
            size: avcc.len() as u32,
            pts_us,
            key,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        if !self.started || self.samples.is_empty() {
            drop(self.file);
            let _ = std::fs::remove_file(&self.path);
            bail!("没有可保存的录屏数据");
        }
        self.file.flush()?;
        let mdat_end = self.written;
        let mdat_size = mdat_end - self.mdat_start;
        self.file.seek(SeekFrom::Start(self.mdat_start))?;
        // 16-byte ISO BMFF 64-bit extended size box header supports recordings > 4GB seamlessly.
        self.file.write_all(&1u32.to_be_bytes())?;
        self.file.write_all(b"mdat")?;
        self.file.write_all(&mdat_size.to_be_bytes())?;
        self.file.seek(SeekFrom::Start(mdat_end))?;
        let moov = build_moov(
            &self.sps,
            &self.pps,
            self.width.max(1),
            self.height.max(1),
            &self.samples,
        );
        self.file.write_all(&moov)?;
        self.file.flush()?;
        Ok(self.path.clone())
    }

    fn write_header(&mut self) -> Result<()> {
        let ftyp = box_ftyp();
        self.file.write_all(&ftyp)?;
        self.written += ftyp.len() as u64;
        self.mdat_start = self.written;
        self.file.write_all(&1u32.to_be_bytes())?;
        self.file.write_all(b"mdat")?;
        self.file.write_all(&0u64.to_be_bytes())?;
        self.written += 16;
        Ok(())
    }
}

fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() { "device".into() } else { s }
}

fn box_ftyp() -> Vec<u8> {
    let mut b = Vec::new();
    write_box(&mut b, b"ftyp", |body| {
        body.extend_from_slice(b"isom");
        body.extend_from_slice(&0x200u32.to_be_bytes());
        body.extend_from_slice(b"isomiso2avc1mp41");
    });
    b
}

fn build_moov(sps: &[u8], pps: &[u8], width: u32, height: u32, samples: &[Sample]) -> Vec<u8> {
    let mut moov = Vec::new();
    write_box(&mut moov, b"moov", |body| {
        write_mvhd(body, samples);
        write_trak(body, sps, pps, width, height, samples);
    });
    moov
}

fn write_mvhd(out: &mut Vec<u8>, samples: &[Sample]) {
    let duration = duration_ms(samples);
    write_box(out, b"mvhd", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&1000u32.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
        b.extend_from_slice(&0x00010000u32.to_be_bytes());
        b.extend_from_slice(&0x0100u16.to_be_bytes());
        b.extend_from_slice(&[0; 10]);
        write_matrix(b, 0);
        b.extend_from_slice(&[0; 24]);
        b.extend_from_slice(&2u32.to_be_bytes());
    });
}

fn write_trak(
    out: &mut Vec<u8>,
    sps: &[u8],
    pps: &[u8],
    width: u32,
    height: u32,
    samples: &[Sample],
) {
    write_box(out, b"trak", |trak| {
        write_tkhd(trak, width, height, duration_ms(samples));
        write_box(trak, b"mdia", |mdia| {
            write_mdhd(mdia, samples);
            write_hdlr(mdia);
            write_minf(mdia, sps, pps, width, height, samples);
        });
    });
}

fn write_tkhd(out: &mut Vec<u8>, width: u32, height: u32, duration: u32) {
    write_box(out, b"tkhd", |b| {
        b.extend_from_slice(&[0, 0, 0, 7]);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        // Decoded/encoded video frames are already upright in both portrait and landscape.
        write_matrix(b, 0);
        b.extend_from_slice(&(width << 16).to_be_bytes());
        b.extend_from_slice(&(height << 16).to_be_bytes());
    });
}

fn write_mdhd(out: &mut Vec<u8>, samples: &[Sample]) {
    let dur = duration_us(samples);
    write_box(out, b"mdhd", |b| {
        if dur > u32::MAX as u64 {
            b.extend_from_slice(&[1, 0, 0, 0]);
            b.extend_from_slice(&0u64.to_be_bytes());
            b.extend_from_slice(&0u64.to_be_bytes());
            b.extend_from_slice(&1_000_000u32.to_be_bytes());
            b.extend_from_slice(&dur.to_be_bytes());
        } else {
            b.extend_from_slice(&[0, 0, 0, 0]);
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(&1_000_000u32.to_be_bytes());
            b.extend_from_slice(&(dur as u32).to_be_bytes());
        }
        b.extend_from_slice(&0x55c4u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
    });
}

fn write_hdlr(out: &mut Vec<u8>) {
    write_box(out, b"hdlr", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(b"vide");
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(b"VideoHandler\0");
    });
}

fn write_minf(
    out: &mut Vec<u8>,
    sps: &[u8],
    pps: &[u8],
    width: u32,
    height: u32,
    samples: &[Sample],
) {
    write_box(out, b"minf", |minf| {
        write_box(minf, b"vmhd", |b| {
            b.extend_from_slice(&[0, 0, 0, 1]);
            b.extend_from_slice(&[0; 8]);
        });
        write_box(minf, b"dinf", |dinf| {
            write_box(dinf, b"dref", |dref| {
                dref.extend_from_slice(&[0, 0, 0, 0]);
                dref.extend_from_slice(&1u32.to_be_bytes());
                write_box(dref, b"url ", |url| {
                    url.extend_from_slice(&[0, 0, 0, 1]);
                });
            });
        });
        write_stbl(minf, sps, pps, width, height, samples);
    });
}

fn write_stbl(
    out: &mut Vec<u8>,
    sps: &[u8],
    pps: &[u8],
    width: u32,
    height: u32,
    samples: &[Sample],
) {
    write_box(out, b"stbl", |stbl| {
        write_stsd(stbl, sps, pps, width, height);
        write_stts(stbl, samples);
        write_stsc(stbl);
        write_stsz(stbl, samples);
        write_stco(stbl, samples);
        write_stss(stbl, samples);
    });
}

fn write_stsd(out: &mut Vec<u8>, sps: &[u8], pps: &[u8], width: u32, height: u32) {
    write_box(out, b"stsd", |stsd| {
        stsd.extend_from_slice(&[0, 0, 0, 0]);
        stsd.extend_from_slice(&1u32.to_be_bytes());
        write_box(stsd, b"avc1", |avc1| {
            avc1.extend_from_slice(&[0; 6]);
            avc1.extend_from_slice(&1u16.to_be_bytes());
            avc1.extend_from_slice(&[0; 16]);
            avc1.extend_from_slice(&(width as u16).to_be_bytes());
            avc1.extend_from_slice(&(height as u16).to_be_bytes());
            avc1.extend_from_slice(&0x00480000u32.to_be_bytes());
            avc1.extend_from_slice(&0x00480000u32.to_be_bytes());
            avc1.extend_from_slice(&0u32.to_be_bytes());
            avc1.extend_from_slice(&1u16.to_be_bytes());
            avc1.extend_from_slice(&[0; 32]);
            avc1.extend_from_slice(&0x0018u16.to_be_bytes());
            avc1.extend_from_slice(&0xffffu16.to_be_bytes());
            write_avcc(avc1, sps, pps);
        });
    });
}

fn write_avcc(out: &mut Vec<u8>, sps: &[u8], pps: &[u8]) {
    write_box(out, b"avcC", |b| {
        b.push(1);
        b.push(*sps.get(1).unwrap_or(&0x64));
        b.push(*sps.get(2).unwrap_or(&0));
        b.push(*sps.get(3).unwrap_or(&0x1f));
        b.push(0xff);
        b.push(0xe1);
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1);
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
    });
}

fn write_stts(out: &mut Vec<u8>, samples: &[Sample]) {
    write_box(out, b"stts", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        let mut entries: Vec<(u32, u32)> = Vec::new();
        for i in 0..samples.len() {
            let delta = if i + 1 < samples.len() {
                samples[i + 1].pts_us.saturating_sub(samples[i].pts_us) as u32
            } else {
                33_333
            };
            if let Some(last) = entries.last_mut() {
                if last.1 == delta {
                    last.0 += 1;
                    continue;
                }
            }
            entries.push((1, delta.max(1)));
        }
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (count, delta) in entries {
            b.extend_from_slice(&count.to_be_bytes());
            b.extend_from_slice(&delta.to_be_bytes());
        }
    });
}

fn write_stsc(out: &mut Vec<u8>) {
    write_box(out, b"stsc", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
    });
}

fn write_stsz(out: &mut Vec<u8>, samples: &[Sample]) {
    write_box(out, b"stsz", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for s in samples {
            b.extend_from_slice(&s.size.to_be_bytes());
        }
    });
}

fn write_stco(out: &mut Vec<u8>, samples: &[Sample]) {
    let needs_64 = samples.iter().any(|s| s.offset > u32::MAX as u64);
    if needs_64 {
        write_box(out, b"co64", |b| {
            b.extend_from_slice(&[0, 0, 0, 0]);
            b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            for s in samples {
                b.extend_from_slice(&s.offset.to_be_bytes());
            }
        });
    } else {
        write_box(out, b"stco", |b| {
            b.extend_from_slice(&[0, 0, 0, 0]);
            b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            for s in samples {
                b.extend_from_slice(&(s.offset as u32).to_be_bytes());
            }
        });
    }
}

fn write_stss(out: &mut Vec<u8>, samples: &[Sample]) {
    let keys: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.key)
        .map(|(i, _)| (i + 1) as u32)
        .collect();
    write_box(out, b"stss", |b| {
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&(keys.len() as u32).to_be_bytes());
        for k in keys {
            b.extend_from_slice(&k.to_be_bytes());
        }
    });
}

fn duration_us(samples: &[Sample]) -> u64 {
    samples
        .last()
        .map(|s| s.pts_us.saturating_sub(samples[0].pts_us) + 33_333)
        .unwrap_or(0)
}

fn duration_ms(samples: &[Sample]) -> u32 {
    (duration_us(samples) / 1000) as u32
}

fn write_matrix(out: &mut Vec<u8>, rotation: u32) {
    let (a, b, c, d) = match rotation {
        90 => (0i32, 0x00010000, -0x00010000, 0),
        180 => (-0x00010000, 0, 0, -0x00010000),
        270 => (0, -0x00010000, 0x00010000, 0),
        _ => (0x00010000, 0, 0, 0x00010000),
    };
    for v in [a, b, 0, c, d, 0, 0, 0, 0x40000000] {
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(kind);
    f(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_co64_for_offsets_over_4gb() {
        let small = vec![Sample {
            offset: 40,
            size: 100,
            pts_us: 0,
            key: true,
        }];
        let mut out_small = Vec::new();
        write_stco(&mut out_small, &small);
        assert_eq!(&out_small[4..8], b"stco");

        let large = vec![Sample {
            offset: u32::MAX as u64 + 128,
            size: 100,
            pts_us: 0,
            key: true,
        }];
        let mut out_large = Vec::new();
        write_stco(&mut out_large, &large);
        assert_eq!(&out_large[4..8], b"co64");
    }

    #[test]
    fn landscape_moov_uses_identity_matrix() {
        let samples = vec![Sample {
            offset: 40,
            size: 16,
            pts_us: 0,
            key: true,
        }];
        let moov = build_moov(&[0x67, 0x64, 0x00, 0x28], &[0x68, 0xee], 1920, 1080, &samples);
        let tkhd_pos = moov.windows(4).position(|w| w == b"tkhd").unwrap();
        // matrix starts at tkhd header (4) + version/flags(4) + fields(36) = +44 bytes after "tkhd"
        let matrix_start = tkhd_pos + 4 + 4 + 36;
        let a = i32::from_be_bytes(moov[matrix_start..matrix_start + 4].try_into().unwrap());
        let b = i32::from_be_bytes(moov[matrix_start + 4..matrix_start + 8].try_into().unwrap());
        assert_eq!(a, 0x0001_0000);
        assert_eq!(b, 0);
    }
}

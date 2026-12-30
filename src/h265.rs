use crate::h264;

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| (b >> 1) & 0x3f).unwrap_or(0)
}

pub fn extract_vps_sps_pps_from_nals<'a>(
    nals: &[&'a [u8]],
) -> (Option<&'a [u8]>, Option<&'a [u8]>, Option<&'a [u8]>) {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    for &nal in nals {
        match nal_type(nal) {
            32 => vps = Some(nal),
            33 => sps = Some(nal),
            34 => pps = Some(nal),
            _ => {}
        }
    }
    (vps, sps, pps)
}

pub fn write_sample_hvcc_from_nals(nals: &[&[u8]], out: &mut Vec<u8>) -> bool {
    out.clear();
    let total: usize = nals
        .iter()
        .filter(|nal| !matches!(nal_type(nal), 32 | 33 | 34 | 35))
        .map(|n| 4 + n.len())
        .sum();
    if total == 0 {
        return false;
    }
    out.reserve(total);
    for &nal in nals {
        if !matches!(nal_type(nal), 32 | 33 | 34 | 35) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    }
    true
}

#[allow(dead_code)]
pub fn write_sample_hvcc(data: &[u8], out: &mut Vec<u8>) -> bool {
    let nals = h264::split_nals(data);
    write_sample_hvcc_from_nals(&nals, out)
}


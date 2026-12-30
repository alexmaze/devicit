pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    if data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]) {
        split_annexb(data)
    } else {
        split_avcc(data)
    }
}

fn find_start_code(data: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let len = data.len();
    while i + 2 < len {
        if data[i] == 0 {
            if data[i + 1] == 0 {
                if data[i + 2] == 1 {
                    return Some((i, i + 3));
                }
                if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                    return Some((i, i + 4));
                }
            }
            i += 1;
        } else if data[i + 1] == 0 {
            i += 1;
        } else if data[i + 2] == 0 {
            i += 2;
        } else {
            i += 3;
        }
    }
    None
}

fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::with_capacity(4);
    let Some((_, mut start)) = find_start_code(data, 0) else {
        return nals;
    };
    while let Some((end, next_start)) = find_start_code(data, start) {
        if start < end {
            nals.push(&data[start..end]);
        }
        start = next_start;
    }
    if start < data.len() {
        nals.push(&data[start..]);
    }
    nals
}

fn split_avcc(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::with_capacity(4);
    let mut i = 0;
    while i + 4 <= data.len() {
        let len = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if len == 0 || i + len > data.len() {
            break;
        }
        nals.push(&data[i..i + len]);
        i += len;
    }
    nals
}

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

#[allow(dead_code)]
pub fn to_annexb_unit(nals: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = nals.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(total);
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

#[allow(dead_code)]
pub fn write_avcc_slices(nals: &[&[u8]], out: &mut Vec<u8>) -> bool {
    out.clear();
    let total: usize = nals.iter().map(|n| 4 + n.len()).sum();
    if total == 0 {
        return false;
    }
    out.reserve(total);
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    true
}

pub fn write_sample_avcc(data: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    out.reserve(data.len() + 16);
    let mut wrote = false;
    for nal in split_nals(data) {
        let t = nal_type(nal);
        if t != 7 && t != 8 && t != 9 {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
            wrote = true;
        }
    }
    wrote
}

pub fn extract_sps_pps(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    for nal in split_nals(data) {
        match nal_type(nal) {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

pub fn extract_sps_pps_slices(data: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let mut sps = None;
    let mut pps = None;
    for nal in split_nals(data) {
        match nal_type(nal) {
            7 => sps = Some(nal),
            8 => pps = Some(nal),
            _ => {}
        }
    }
    (sps, pps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annexb_handles_3_and_4_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 0x42, 0x1f, // SPS (type 7)
            0, 0, 1, 0x68, 0xce, // PPS (type 8) with 3-byte start code
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR (type 5)
        ];
        let nals = split_nals(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0x1f]);
        assert_eq!(nals[1], &[0x68, 0xce]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x00]);

        let mut avcc = Vec::new();
        assert!(write_sample_avcc(&data, &mut avcc));
        assert_eq!(avcc, vec![0, 0, 0, 4, 0x65, 0x88, 0x84, 0x00]);
    }
}

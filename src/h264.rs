pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    if data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]) {
        split_annexb(data)
    } else {
        split_avcc(data)
    }
}

fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        let start = if data[i..].starts_with(&[0, 0, 0, 1]) {
            i + 4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut j = start;
        while j + 3 < data.len()
            && !data[j..].starts_with(&[0, 0, 1])
            && !data[j..].starts_with(&[0, 0, 0, 1])
        {
            j += 1;
        }
        if j + 3 >= data.len() {
            j = data.len();
        }
        if start < j {
            nals.push(&data[start..j]);
        }
        i = j;
    }
    nals
}

fn split_avcc(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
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

pub fn to_annexb_unit(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

pub fn to_avcc(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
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

pub fn sample_nals(data: &[u8]) -> Vec<Vec<u8>> {
    split_nals(data)
        .into_iter()
        .filter(|nal| {
            let t = nal_type(nal);
            t != 7 && t != 8 && t != 9
        })
        .map(|nal| nal.to_vec())
        .collect()
}

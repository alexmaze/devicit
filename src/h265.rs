use crate::h264;

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| (b >> 1) & 0x3f).unwrap_or(0)
}

pub fn extract_vps_sps_pps(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    for nal in h264::split_nals(data) {
        match nal_type(nal) {
            32 => vps = Some(nal.to_vec()),
            33 => sps = Some(nal.to_vec()),
            34 => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (vps, sps, pps)
}

pub fn sample_nals(data: &[u8]) -> Vec<Vec<u8>> {
    h264::split_nals(data)
        .into_iter()
        .filter(|nal| {
            let t = nal_type(nal);
            t != 32 && t != 33 && t != 34 && t != 35
        })
        .map(|nal| nal.to_vec())
        .collect()
}


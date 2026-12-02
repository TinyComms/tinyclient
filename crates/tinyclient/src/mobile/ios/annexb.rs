//! The byte-stream half of the H.264 codec: no system calls, so the desktop's tests run it
//! (`main.rs` includes this file under `cfg(test)`).

pub(super) const START: [u8; 4] = [0, 0, 0, 1];

/// Splits Annex B into NAL units (without start codes).
pub(super) fn nal_units(annex_b: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut index = 0;
    let mut start = None;
    while index + 3 <= annex_b.len() {
        let three = annex_b[index] == 0 && annex_b[index + 1] == 0 && annex_b[index + 2] == 1;
        if three {
            if let Some(from) = start {
                let mut end = index;
                while end > from && annex_b[end - 1] == 0 {
                    end -= 1;
                }
                units.push(&annex_b[from..end]);
            }
            index += 3;
            start = Some(index);
        } else {
            index += 1;
        }
    }
    if let Some(from) = start {
        if from < annex_b.len() {
            units.push(&annex_b[from..]);
        }
    }
    units.into_iter().filter(|unit| !unit.is_empty()).collect()
}

/// AVCC (4-byte big-endian lengths) to Annex B.
pub(super) fn avcc_to_annex_b(avcc: &[u8], out: &mut Vec<u8>) -> bool {
    let mut idr = false;
    let mut index = 0;
    while index + 4 <= avcc.len() {
        let length = u32::from_be_bytes([avcc[index], avcc[index + 1], avcc[index + 2], avcc[index + 3]]) as usize;
        index += 4;
        if length == 0 || index + length > avcc.len() {
            break;
        }
        idr |= avcc[index] & 0x1f == 5;
        out.extend_from_slice(&START);
        out.extend_from_slice(&avcc[index..index + length]);
        index += length;
    }
    idr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_splits_on_three_and_four_byte_start_codes() {
        let stream = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        let units = nal_units(&stream);
        assert_eq!(units, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
    }

    #[test]
    fn avcc_becomes_annex_b_and_reports_an_idr() {
        let avcc = [0, 0, 0, 2, 0x65, 9, 0, 0, 0, 1, 0x41];
        let mut out = Vec::new();
        assert!(avcc_to_annex_b(&avcc, &mut out));
        assert_eq!(out, vec![0, 0, 0, 1, 0x65, 9, 0, 0, 0, 1, 0x41]);
    }
}

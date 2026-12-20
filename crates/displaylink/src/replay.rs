//! Recordings of the DisplayLink bulk stream: per transfer,
//! an i64 time in 100 ns units since recording started, an i32 length, then
//! the bytes, all little-endian. A truncated tail is ignored.

/// One recorded transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorded<'a> {
    /// 100 ns units since the recording started.
    pub ticks: i64,
    pub data: &'a [u8],
}

/// The transfers of a recording, in order.
pub fn transfers(recording: &[u8]) -> impl Iterator<Item = Recorded<'_>> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let header = recording.get(pos..pos.checked_add(12)?)?;
        let ticks = i64::from_le_bytes(header[0..8].try_into().unwrap());
        let len = i32::from_le_bytes(header[8..12].try_into().unwrap());
        let len = usize::try_from(len).ok()?;
        let data = recording.get(pos + 12..(pos + 12).checked_add(len)?)?;
        pos += 12 + len;
        Some(Recorded { ticks, data })
    })
}

/// Appends one transfer in the recording format.
pub fn record(out: &mut Vec<u8>, ticks: i64, transfer: &[u8]) {
    out.extend_from_slice(&ticks.to_le_bytes());
    out.extend_from_slice(&(transfer.len() as i32).to_le_bytes());
    out.extend_from_slice(transfer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_truncated_tail() {
        let mut f = Vec::new();
        record(&mut f, 5, &[1, 2, 3]);
        record(&mut f, 9, &[]);
        record(&mut f, 12, &[4; 10]);
        f.truncate(f.len() - 1);
        let t: Vec<_> = transfers(&f).collect();
        assert_eq!(t, vec![Recorded { ticks: 5, data: &[1, 2, 3] }, Recorded { ticks: 9, data: &[] }]);
        let mut g = Vec::new();
        g.extend_from_slice(&0i64.to_le_bytes());
        g.extend_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(transfers(&g).count(), 0);
    }
}

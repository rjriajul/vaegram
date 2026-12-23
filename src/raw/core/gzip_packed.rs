use std::io::Read;

use super::Error;
use super::primitives::read_bytes;

/// The constructor id of `gzip_packed`.
pub const ID: u32 = 0x3072cfa1;

/// Cap on the unpacked size, so a tiny packet can't make us allocate gigabytes.
const MAX_UNPACKED: usize = 32 << 20;

/// The most bytes one byte of deflate data can unpack to.
const MAX_RATIO: usize = 1032;

/// The TL bytes inside a whole `gzip_packed` object, read from after its constructor id (which isn't checked).
/// Output stops at 32 MiB, so a bigger payload comes back cut short. Fails with [`Error::InvalidGzip`] when the
/// data doesn't decompress.
pub fn unpack(body: &[u8]) -> Result<Vec<u8>, Error> {
    let mut buf = body.get(4..).ok_or(Error::UnexpectedEof)?;
    let packed = read_bytes(&mut buf)?;
    let mut out = Vec::with_capacity(capacity(packed));
    flate2::bufread::GzDecoder::new(packed)
        .take(MAX_UNPACKED as u64)
        .read_to_end(&mut out)
        .map_err(|_| Error::InvalidGzip)?;
    Ok(out)
}

// A gzip stream ends in its unpacked size. That comes from the network, so it only sizes the buffer, and no larger
// than the data could fill.
fn capacity(packed: &[u8]) -> usize {
    let claimed = packed.last_chunk().map_or(0, |size| u32::from_le_bytes(*size) as usize);
    claimed.min(packed.len().saturating_mul(MAX_RATIO)).min(MAX_UNPACKED)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{ID, MAX_UNPACKED, capacity, unpack};
    use crate::raw::Serializable;

    fn packed(plain: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(plain).unwrap();
        let gz = gz.finish().unwrap();
        let mut body = ID.to_bytes();
        gz.serialize(&mut body);
        body
    }

    #[test]
    fn an_answer_unpacks_into_a_buffer_of_its_own_size() {
        let plain: Vec<u8> = (0..20_000u32).flat_map(|n| (n % 251).to_le_bytes()).collect();
        let out = unpack(&packed(&plain)).unwrap();
        assert_eq!(out, plain);
        assert!(out.capacity() < plain.len() + 64, "{} bytes for {}", out.capacity(), plain.len());
        assert_eq!(unpack(&packed(&[])), Ok(Vec::new()));
    }

    #[test]
    fn a_claimed_size_allocates_no_more_than_the_data_could_fill() {
        assert!(capacity(&[0xff; 30]) < 32_000);
        assert_eq!(capacity(&vec![0xff; 1 << 20]), MAX_UNPACKED);
        assert_eq!(capacity(&[0xff; 3]), 0);
    }
}

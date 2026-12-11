//! Minimal zero-dependency Protobuf wire-format decoder shared by OSM PBF and GTFS-RT.

#[derive(Clone, Copy)]
pub struct PbReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PbReader<'a> {
    #[inline]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub fn eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn read_varint(&mut self) -> Option<u64> {
        let mut res = 0u64;
        let mut shift = 0u32;
        while self.pos < self.buf.len() && shift < 64 {
            let b = self.buf[self.pos];
            self.pos += 1;
            res |= ((b & 0x7f) as u64) << shift;
            if (b & 0x80) == 0 {
                return Some(res);
            }
            shift += 7;
        }
        None
    }

    #[inline]
    pub fn read_sint64(&mut self) -> Option<i64> {
        let v = self.read_varint()?;
        Some(((v >> 1) as i64) ^ (-((v & 1) as i64)))
    }

    #[inline]
    #[allow(dead_code)]
    pub fn read_sint32(&mut self) -> Option<i32> {
        let v = self.read_varint()? as u32;
        Some(((v >> 1) as i32) ^ (-((v & 1) as i32)))
    }

    #[inline]
    pub fn read_tag(&mut self) -> Option<(u32, u8)> {
        if self.eof() {
            return None;
        }
        let tag = self.read_varint()?;
        Some(((tag >> 3) as u32, (tag & 0x07) as u8))
    }

    #[inline]
    pub fn read_bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if self.pos.checked_add(len)? > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Some(s)
    }

    #[inline]
    pub fn read_str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.read_bytes()?).ok()
    }

    #[inline]
    pub fn read_fixed32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let v = u32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }

    #[inline]
    pub fn read_fixed64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }

    #[inline]
    pub fn skip(&mut self, wire_type: u8) -> Option<()> {
        match wire_type {
            0 => {
                self.read_varint()?;
                Some(())
            }
            1 => {
                self.read_fixed64()?;
                Some(())
            }
            2 => {
                self.read_bytes()?;
                Some(())
            }
            5 => {
                self.read_fixed32()?;
                Some(())
            }
            _ => None,
        }
    }
}

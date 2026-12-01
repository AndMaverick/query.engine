//! Fixed size pages with a CRC32 checksum in the first four bytes.

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
pub type PageId = u32;

pub const T_FREE: u8 = 0;
pub const T_HEADER: u8 = 1;
pub const T_LEAF: u8 = 2;
pub const T_INTERNAL: u8 = 3;
pub const T_OVERFLOW: u8 = 4;

#[derive(Clone)]
pub struct Page(pub Box<[u8; PAGE_SIZE]>);

impl Page {
    pub fn zeroed() -> Page {
        Page(Box::new([0u8; PAGE_SIZE]))
    }
    pub fn from_slice(b: &[u8]) -> Page {
        let mut p = Page::zeroed();
        p.0.copy_from_slice(b);
        p
    }
    pub fn kind(&self) -> u8 {
        self.0[4]
    }
    pub fn set_kind(&mut self, k: u8) {
        self.0[4] = k;
    }
    pub fn u16_at(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.0[off], self.0[off + 1]])
    }
    pub fn set_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    pub fn u32_at(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().unwrap())
    }
    pub fn set_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    /// Compute and store the checksum over bytes 4..PAGE_SIZE.
    pub fn seal(&mut self) {
        let c = crc32fast::hash(&self.0[4..]);
        self.0[..4].copy_from_slice(&c.to_le_bytes());
    }
    pub fn stored_crc(&self) -> u32 {
        u32::from_le_bytes(self.0[..4].try_into().unwrap())
    }
    pub fn checksum_ok(&self) -> bool {
        self.stored_crc() == crc32fast::hash(&self.0[4..])
    }
    pub fn verify(&self, id: PageId, origin: &str) -> Result<()> {
        if self.checksum_ok() { Ok(()) } else { Err(Error::corrupt(format!("checksum mismatch on page {id} ({origin})"))) }
    }
}

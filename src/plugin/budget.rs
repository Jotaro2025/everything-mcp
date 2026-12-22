//! Cooperative request budgets. Every successful OS read is charged, including
//! bytes later rejected as binary or malformed. Blocking filesystem calls may
//! still be delayed by Windows/network drivers; checks run between operations.

use std::io::{self, Read};
use std::time::{Duration, Instant};

pub(crate) struct ScanBudget {
    pub bytes: u64,
    limit: u64,
    pub(crate) deadline: Instant,
    pub stop_reason: Option<&'static str>,
}

impl ScanBudget {
    pub fn remaining_bytes(&self) -> u64 {
        self.limit.saturating_sub(self.bytes)
    }
    pub fn new(limit: u64, duration: Duration) -> Self {
        Self::until(limit, Instant::now() + duration)
    }

    pub fn until(limit: u64, deadline: Instant) -> Self {
        Self {
            bytes: 0,
            limit,
            deadline,
            stop_reason: None,
        }
    }

    pub fn check(&mut self) -> bool {
        if self.stop_reason.is_none() {
            self.stop_reason = if crate::mcp::server::request_cancelled() {
                Some("cancelled")
            } else if Instant::now() >= self.deadline {
                Some("deadline")
            } else {
                None
            };
        }
        self.stop_reason.is_none()
    }

    pub fn read(&mut self, reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
        if !self.check() {
            return Err(io::Error::other(self.stop_reason.unwrap_or("cancelled")));
        }
        // saturating_sub：bytes 理论上不超过 limit（每次读都按剩余量
        // 钳制），但外部直接改 pub bytes 时下溢 panic 会带走宿主
        // （panic=abort），这里 fail-closed 成 0 容量。
        let capacity = self.remaining_bytes().min(buf.len() as u64) as usize;
        if capacity == 0 && !buf.is_empty() {
            self.stop_reason = Some("byte_budget");
            return Err(io::Error::other("scan byte budget exhausted"));
        }
        let n = reader.read(&mut buf[..capacity])?;
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_charges_bytes_and_clamps_at_limit() {
        let mut budget = ScanBudget::new(5, Duration::from_secs(60));
        let mut reader = Cursor::new(b"0123456789".to_vec());
        let mut buf = [0u8; 8];
        // 容量被剩余预算钳到 5，只读 5 字节。
        assert_eq!(budget.read(&mut reader, &mut buf).unwrap(), 5);
        assert_eq!(&buf[..5], b"01234");
        assert_eq!(budget.bytes, 5);
        assert_eq!(budget.remaining_bytes(), 0);
        // 预算耗尽后再读：报错且 stop_reason 记为 byte_budget。
        assert!(budget.read(&mut reader, &mut buf).is_err());
        assert_eq!(budget.stop_reason, Some("byte_budget"));
        // stop_reason 粘性：check 不再翻案。
        assert!(!budget.check());
        assert_eq!(budget.stop_reason, Some("byte_budget"));
    }

    #[test]
    fn read_under_limit_counts_every_byte() {
        let mut budget = ScanBudget::new(100, Duration::from_secs(60));
        let mut reader = Cursor::new(b"abc".to_vec());
        let mut buf = [0u8; 8];
        assert_eq!(budget.read(&mut reader, &mut buf).unwrap(), 3);
        assert_eq!(budget.bytes, 3);
        assert_eq!(budget.remaining_bytes(), 97);
        // EOF 读 0 字节不报错、不计账。
        assert_eq!(budget.read(&mut reader, &mut buf).unwrap(), 0);
        assert_eq!(budget.bytes, 3);
        assert!(budget.check());
    }

    #[test]
    fn expired_deadline_stops_reads() {
        let mut budget = ScanBudget::until(100, Instant::now() - Duration::from_secs(1));
        assert!(!budget.check());
        assert_eq!(budget.stop_reason, Some("deadline"));
        let mut reader = Cursor::new(b"abc".to_vec());
        let mut buf = [0u8; 8];
        assert!(budget.read(&mut reader, &mut buf).is_err());
        assert_eq!(budget.bytes, 0);
    }

    #[test]
    fn remaining_bytes_saturates_instead_of_underflowing() {
        let mut budget = ScanBudget::new(5, Duration::from_secs(60));
        budget.bytes = 10; // 外部改 pub 字段造出的越界状态
        assert_eq!(budget.remaining_bytes(), 0);
        let mut reader = Cursor::new(b"abc".to_vec());
        let mut buf = [0u8; 8];
        // 不 panic，fail-closed 报预算耗尽。
        assert!(budget.read(&mut reader, &mut buf).is_err());
        assert_eq!(budget.stop_reason, Some("byte_budget"));
    }
}

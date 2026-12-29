//! ROS 2 sensor messages use only 1- and 4-byte alignment in the CDR
//! envelope. Pixel and point buffers have their own byte order and layout.

pub(super) struct Cdr<'a> {
    bytes: &'a [u8],
    pos: usize,
    le: bool,
    v2: bool,
    delimited: bool,
}

impl<'a> Cdr<'a> {
    pub fn message<T>(
        data: &'a [u8],
        read: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let [hi, lo, _, options, bytes @ ..] = data else {
            return Err("CDR 封装头不完整".into());
        };
        let tag = u16::from_be_bytes([*hi, *lo]);
        // RTPS representation identifiers and their XTypes ENC_HEADER equivalents.
        let (v2, delimited) = match tag {
            0 | 1 => (false, false),
            6 | 7 | 0x10 | 0x11 => (true, false),
            8 | 9 | 0x14 | 0x15 => (true, true),
            _ => return Err(format!("不支持 CDR 表示 0x{tag:04x}")),
        };
        let mut reader = Self {
            bytes,
            pos: 0,
            le: tag & 1 != 0,
            v2,
            delimited,
        };
        let value = reader.structure(read)?;
        let tail = &bytes[reader.pos..];
        if !tail.is_empty()
            && (tail.len() > 3
                || !bytes.len().is_multiple_of(4)
                || (tail.len() != (options & 3) as usize && tail.iter().any(|&b| b != 0)))
        {
            return Err("CDR 载荷含多余数据".into());
        }
        Ok(value)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or("CDR 长度溢出")?;
        let part = self.bytes.get(self.pos..end).ok_or("CDR 数据不完整")?;
        self.pos = end;
        Ok(part)
    }

    pub fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    pub fn flag(&mut self) -> Result<bool, String> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("无效的布尔标志".into()),
        }
    }

    pub fn word(&mut self) -> Result<usize, String> {
        self.pos = self.pos.next_multiple_of(4);
        let b = self.take(4)?.try_into().unwrap();
        Ok(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        } as usize)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], String> {
        let n = self.word()?;
        self.take(n)
    }

    pub fn string(&mut self) -> Result<&'a str, String> {
        let s = self
            .bytes()?
            .strip_suffix(&[0])
            .ok_or("CDR 字符串缺少结束符")?;
        if s.len() > 1024 || s.contains(&0) {
            return Err("CDR 字符串过长或含空字符".into());
        }
        std::str::from_utf8(s).map_err(|_| "CDR 字符串不是 UTF-8".into())
    }

    // Each DHEADER starts on a four-byte boundary. A sub-reader prevents
    // malformed nested lengths from consuming the next field.
    fn block<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let mut sub = Self {
            bytes: self.bytes()?,
            pos: 0,
            ..*self
        };
        let value = read(&mut sub)?;
        if sub.pos != sub.bytes.len() {
            return Err("CDR2 分段长度不匹配".into());
        }
        Ok(value)
    }

    pub fn structure<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.delimited {
            self.block(read)
        } else {
            read(self)
        }
    }

    // Even PLAIN_CDR2 delimits sequences of non-primitive elements.
    pub fn structures<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.v2 {
            self.block(read)
        } else {
            read(self)
        }
    }

    pub fn header(&mut self) -> Result<String, String> {
        let (sec, ns, frame) = self.structure(|r| {
            let (sec, ns) = r.structure(|r| Ok((r.word()? as i32, r.word()?)))?;
            Ok((sec, ns, r.string()?))
        })?;
        if ns >= 1_000_000_000 {
            return Err("header.stamp 纳秒超出范围".into());
        }
        let time = i64::from(sec) * 1_000_000_000 + ns as i64;
        let sign = if time < 0 { "-" } else { "" };
        let t = time.unsigned_abs();
        let version = if self.delimited {
            "D_CDR2"
        } else if self.v2 {
            "CDR2"
        } else {
            "CDR1"
        };
        let endian = if self.le { "LE" } else { "BE" };
        Ok(format!(
            "frame_id={frame} · {sign}{}.{:09} s · {version} {endian}",
            t / 1_000_000_000,
            t % 1_000_000_000
        ))
    }
}

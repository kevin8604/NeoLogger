//! DDS-XTypes 1.3 §7.4.3. Narrow the readable slice at each delimiter.
//! Offsets remain relative to the end of the encapsulation, including when
//! unknown mutable members are skipped or a single field is projected.
use super::*;

impl Reader<'_> {
    pub(super) fn v2(&self) -> bool {
        self.representation >= 6
    }

    fn bounded(
        &mut self,
        n: usize,
        allow_tail: bool,
        read: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let bytes = self.bytes;
        let end = self.pos.checked_add(n).ok_or("CDR2 长度溢出")?;
        self.bytes = bytes.get(..end).ok_or("CDR2 声明长度超出边界")?;
        let result = read(self);
        self.bytes = bytes;
        result?;
        if self.pos != end && !allow_tail {
            return Err(format!("CDR2 长度不符，偏移 {}，应结束于 {end}", self.pos));
        }
        self.pos = end;
        Ok(())
    }

    pub(super) fn walk(
        &mut self,
        msg: &Message,
        depth: usize,
        mut field: impl FnMut(&mut Self, &Field) -> Result<(), String>,
    ) -> Result<(), String> {
        if depth >= MAX_DEPTH {
            return Err("嵌套层数超限".into());
        }
        let extent = if !self.v2() {
            Extent::Final
        } else if depth == 0 {
            match self.representation {
                8 | 9 => Extent::Appendable,
                10 | 11 => Extent::Mutable,
                _ => Extent::Final,
            }
        } else {
            msg.2
        };
        let mut visit = |r: &mut Self, f: &Field| {
            // Non-primitive collections have their own delimiter, even if empty.
            if r.v2() && !matches!(f.shape, Shape::One) && f.kind.width().is_none() {
                let n = r.len()?;
                r.bounded(n, false, |r| field(r, f))
            } else {
                field(r, f)
            }
        };
        let mut sequential = |r: &mut Self| {
            if msg.0.is_empty() {
                r.take(1, 1)?;
            }
            for f in &msg.0 {
                if extent == Extent::Appendable && r.pos == r.bytes.len() {
                    break;
                }
                visit(r, f)?;
            }
            Ok(())
        };
        match extent {
            Extent::Final => sequential(self),
            Extent::Appendable => {
                let len = self.len()?;
                self.bounded(len, true, sequential)
            }
            Extent::Mutable => {
                let len = self.len()?;
                self.bounded(len, false, |r| r.members(msg, visit))
            }
        }
    }

    fn members(
        &mut self,
        msg: &Message,
        mut visit: impl FnMut(&mut Self, &Field) -> Result<(), String>,
    ) -> Result<(), String> {
        let by_id = msg.0.iter().map(|f| (f.id, f)).collect::<BTreeMap<_, _>>();
        let mut ids = BTreeSet::new();
        while self.pos < self.bytes.len() {
            let header = u32::from_le_bytes(self.read()?);
            let id = header & 0x0fff_ffff;
            if ids.len() >= MAX_FIELDS || !ids.insert(id) {
                return Err("CDR2 成员重复或数量超限".into());
            }
            let lc = (header >> 28) & 7;
            let len = match lc {
                0..=3 => 1usize << lc,
                4 => self.len()?,
                _ => {
                    // Codes 5–7 reuse the length word as the first word of the value.
                    let n = self.len()?;
                    self.pos -= 4;
                    let unit = match lc {
                        5 => 1,
                        6 => 4,
                        _ => 8,
                    };
                    n.checked_mul(unit)
                        .and_then(|v| v.checked_add(4))
                        .ok_or("CDR2 成员长度溢出")?
                }
            };
            if let Some(f) = by_id.get(&id) {
                self.bounded(len, false, |r| visit(r, f))?;
            } else if header & 0x8000_0000 != 0 {
                return Err(format!("未知的 CDR2 必需成员 {id}"));
            } else {
                self.take(len, 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schema(text: &str) -> Arc<Message> {
        let defs = Definitions::default();
        let mut b = Builder::new(&defs);
        b.add("demo/msg/X", text).unwrap();
        b.message("demo/msg/X", 0).unwrap()
    }
    fn encapsulate(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0, tag, 0, 0];
        if tag >= 8 {
            p.extend((body.len() as u32).to_le_bytes());
        }
        p.extend(body);
        p
    }
    #[test]
    fn plain_big_little_and_delimited_project_and_skip() {
        let msg = schema("uint8 flag\nfloat64[2] v\nuint32 y");
        for tag in [6, 7, 9] {
            let mut body = vec![1, 0, 0, 0];
            for x in [3.5f64, 9.25] {
                body.extend(if tag == 6 {
                    x.to_be_bytes()
                } else {
                    x.to_le_bytes()
                });
            }
            body.extend(if tag == 6 {
                42u32.to_be_bytes()
            } else {
                42u32.to_le_bytes()
            });
            let p = encapsulate(tag, &body);
            assert_eq!(msg.decode(&p, &["v[1]"]).unwrap()["v[1]"], 9.25);
            assert_eq!(msg.decode(&p, &["y"]).unwrap()["y"], 42);
            assert!(msg.decode(&p[..p.len() - 1], &[]).is_err());
        }
    }
    #[test]
    fn array_of_appendable_with_unknown_tail() {
        let msg = schema("Inner[] items\nuint32 last\nMSG: demo/Inner\n#@appendable\nuint32 x");
        let body = [24u32, 2, 8, 11, 999, 4, 12, 99]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let mut p = encapsulate(7, &body);
        assert_eq!(msg.decode(&p, &["items[1].x"]).unwrap()["items[1].x"], 12);
        assert_eq!(msg.decode(&p, &["last"]).unwrap()["last"], 99);
        let mut r = Reader::new(&p, &[], None, false).unwrap();
        assert_eq!(r.json(&msg, "items[0]", 0, &mut 10).unwrap()["x"], 11);
        p[4] = 23;
        assert!(msg.decode(&p, &[]).is_err());
    }
    #[test]
    fn mutable_reordering_unknown_required_and_reused_length() {
        let msg = schema("#@mutable\nuint32 x #@id(4)\nuint32[] v #@id(8)");
        let body = [0x60000008u32, 2, 17, 18, 0x20000001, 123, 0x40000004, 4, 99]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let mut p = encapsulate(11, &body);
        let v = msg.decode(&p, &[]).unwrap();
        assert_eq!(v["v[1]"], 18);
        assert_eq!(v["x"], 99);
        p[27] |= 0x80;
        assert!(msg.decode(&p, &[]).is_err());
    }
}

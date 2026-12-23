//! Just enough protobuf to read and write OTLP.
//!
//! The reader walks borrowed slices and allocates nothing, so a hostile body
//! cannot make it use more memory than it was sent. A generated decoder builds
//! every message first, and two input bytes can cost a hundred in memory.

/// The bytes are not the message they claim to be. Carries no detail on
/// purpose: the detail would be the sender's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

impl<'a> Value<'a> {
    pub fn bytes(self) -> Result<&'a [u8], Malformed> {
        match self {
            Value::Bytes(b) => Ok(b),
            _ => Err(Malformed),
        }
    }

    pub fn text(self) -> Result<&'a str, Malformed> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Malformed)
    }

    pub fn varint(self) -> Result<u64, Malformed> {
        match self {
            Value::Varint(n) => Ok(n),
            _ => Err(Malformed),
        }
    }

    pub fn fixed64(self) -> Result<u64, Malformed> {
        match self {
            Value::Fixed64(n) => Ok(n),
            _ => Err(Malformed),
        }
    }
}

/// The fields of one message, in wire order.
pub struct Fields<'a> {
    rest: &'a [u8],
}

impl<'a> Fields<'a> {
    pub fn new(message: &'a [u8]) -> Self {
        Self { rest: message }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if n > self.rest.len() {
            return Err(Malformed);
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Ok(head)
    }

    fn varint(&mut self) -> Result<u64, Malformed> {
        let mut out = 0u64;
        for i in 0..10 {
            let b = self.take(1)?[0];
            // The tenth byte holds one bit.
            if i == 9 && b > 1 {
                return Err(Malformed);
            }
            out |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err(Malformed)
    }

    fn field(&mut self) -> Result<(u32, Value<'a>), Malformed> {
        let key = self.varint()?;
        let number = u32::try_from(key >> 3).map_err(|_| Malformed)?;
        if number == 0 {
            return Err(Malformed);
        }
        let value = match key & 7 {
            0 => Value::Varint(self.varint()?),
            1 => Value::Fixed64(u64::from_le_bytes(
                self.take(8)?.try_into().map_err(|_| Malformed)?,
            )),
            2 => {
                let n = usize::try_from(self.varint()?).map_err(|_| Malformed)?;
                Value::Bytes(self.take(n)?)
            }
            5 => Value::Fixed32(u32::from_le_bytes(
                self.take(4)?.try_into().map_err(|_| Malformed)?,
            )),
            // Groups. OTLP has none.
            _ => return Err(Malformed),
        };
        Ok((number, value))
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<(u32, Value<'a>), Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let r = self.field();
        if r.is_err() {
            self.rest = &[];
        }
        Some(r)
    }
}

/// Appends fields to a message under construction.
#[derive(Debug, Default)]
pub struct Writer(Vec<u8>);

impl Writer {
    pub fn finish(self) -> Vec<u8> {
        self.0
    }

    fn raw_varint(&mut self, mut n: u64) {
        while n >= 0x80 {
            self.0.push(n as u8 | 0x80);
            n >>= 7;
        }
        self.0.push(n as u8);
    }

    fn key(&mut self, number: u32, wire_type: u32) {
        self.raw_varint(u64::from(number << 3 | wire_type));
    }

    pub fn varint(&mut self, number: u32, n: u64) {
        self.key(number, 0);
        self.raw_varint(n);
    }

    pub fn fixed64(&mut self, number: u32, n: u64) {
        self.key(number, 1);
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    pub fn double(&mut self, number: u32, v: f64) {
        self.fixed64(number, v.to_bits());
    }

    pub fn text(&mut self, number: u32, s: &str) {
        self.key(number, 2);
        self.raw_varint(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }

    pub fn message(&mut self, number: u32, build: impl FnOnce(&mut Writer)) {
        let mut inner = Writer::default();
        build(&mut inner);
        self.key(number, 2);
        self.raw_varint(inner.0.len() as u64);
        self.0.append(&mut inner.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back() {
        let mut w = Writer::default();
        w.varint(1, u64::MAX);
        w.fixed64(2, 7);
        w.message(3, |m| m.text(1, "é"));
        w.double(4, -0.5);
        let bytes = w.finish();
        let got: Vec<_> = Fields::new(&bytes).map(Result::unwrap).collect();
        assert_eq!(got[0], (1, Value::Varint(u64::MAX)));
        assert_eq!(got[1], (2, Value::Fixed64(7)));
        let inner = got[2].1.bytes().unwrap();
        let (_, v) = Fields::new(inner).next().unwrap().unwrap();
        assert_eq!(v.text(), Ok("é"));
        assert_eq!(got[3], (4, Value::Fixed64((-0.5f64).to_bits())));
    }

    #[test]
    fn a_length_past_the_end_or_an_endless_varint_is_malformed() {
        for bad in [
            &[0x0a, 0x05, 1][..],
            &[
                0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
            ][..],
            &[0x80; 12][..],
            &[0x0b][..],
            &[0x00, 0x01][..],
        ] {
            assert!(Fields::new(bad).any(|f| f.is_err()), "{bad:?}");
        }
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..400)) {
            for f in Fields::new(&bytes) { let _ = f; }
        }
    }
}

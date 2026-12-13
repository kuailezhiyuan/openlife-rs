//! Shared protobuf cursor. The public Fields interface only exposes varints
//! and bytes, while typed codecs also need fixed64 and whole-message checks.
use super::take_varint;

#[derive(Clone, Copy)]
pub(super) enum Value<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    Double(f64),
    Fixed32,
}

pub(super) fn next<'a>(rest: &mut &'a [u8]) -> Option<(u32, Value<'a>)> {
    let tag = u32::try_from(take_varint(rest)?).ok()?;
    let number = tag >> 3;
    if number == 0 {
        return None;
    }
    let value = match tag & 7 {
        0 => Value::Int(take_varint(rest)?),
        1 => Value::Double(f64::from_le_bytes(rest.split_off(..8)?.try_into().unwrap())),
        2 => {
            let len = usize::try_from(take_varint(rest)?).ok()?;
            Value::Bytes(rest.split_off(..len)?)
        }
        5 => {
            rest.split_off(..4)?;
            Value::Fixed32
        }
        _ => return None,
    };
    Some((number, value))
}

pub(crate) struct Reader<'a>(Vec<(u32, Value<'a>)>);

impl<'a> Reader<'a> {
    pub(crate) fn parse(mut body: &'a [u8]) -> Option<Self> {
        let mut fields = Vec::new();
        while !body.is_empty() {
            fields.push(next(&mut body)?);
        }
        Some(Self(fields))
    }

    // Some NextTurn senders include both wire types for field 6.
    pub(crate) fn last_int(&self, number: u32) -> Option<i32> {
        self.0.iter().rev().find_map(|&(n, v)| match v {
            Value::Int(value) if n == number => Some(value as i32),
            _ => None,
        })
    }

    fn last(&self, number: u32) -> Option<Value<'a>> {
        self.0
            .iter()
            .rev()
            .find(|(n, _)| *n == number)
            .map(|(_, v)| *v)
    }

    pub(crate) fn uint(&self, number: u32) -> Option<u64> {
        match self.last(number)? {
            Value::Int(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn int(&self, number: u32) -> Option<i32> {
        self.uint(number).map(|v| v as i32)
    }

    pub(crate) fn double(&self, number: u32) -> Option<f64> {
        match self.last(number)? {
            Value::Double(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn bytes(&self, number: u32) -> Option<&'a [u8]> {
        match self.last(number)? {
            Value::Bytes(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn entries(&self, number: u32) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |&(n, v)| match v {
            Value::Bytes(value) if n == number => Some(value),
            _ => None,
        })
    }
}

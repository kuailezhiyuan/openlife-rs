//! ACTION3 (0x6800E), Carlife_on_box d9397d90 hu_lab/touch.py.
//! Big-endian Android action followed by one to ten (id, x, y) records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pointer {
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackedTouch {
    action: u32,
    points: Vec<Pointer>,
}

impl PackedTouch {
    pub fn new(action: u32, points: Vec<Pointer>) -> Option<Self> {
        if !(1..=10).contains(&points.len()) {
            return None;
        }
        let index = (action >> 8) as usize;
        match action & 255 {
            0 | 1 if index == 0 && points.len() == 1 => {}
            2 | 3 if index == 0 => {}
            5 | 6 if points.len() >= 2 && index < points.len() => {}
            _ => return None,
        }
        let mut seen = 0u32;
        for point in &points {
            let mask = 1u32.checked_shl(point.id.into())?;
            if seen & mask != 0 {
                return None;
            }
            seen |= mask;
        }
        Some(Self { action, points })
    }
    pub fn action(&self) -> u32 {
        self.action
    }
    pub fn points(&self) -> &[Pointer] {
        &self.points
    }
    pub fn decode(body: &[u8]) -> Option<Self> {
        let (header, data) = body.split_first_chunk::<4>()?;
        let (records, remainder) = data.as_chunks::<5>();
        if records.len() > 10 || !remainder.is_empty() {
            return None;
        }
        let points = records
            .iter()
            .map(|p| Pointer {
                id: p[0],
                x: u16::from_be_bytes([p[1], p[2]]),
                y: u16::from_be_bytes([p[3], p[4]]),
            })
            .collect();
        Self::new(u32::from_be_bytes(*header), points)
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = self.action.to_be_bytes().to_vec();
        for p in &self.points {
            out.push(p.id);
            out.extend(p.x.to_be_bytes());
            out.extend(p.y.to_be_bytes());
        }
        out
    }
}

// The little NBT needed to move tags from a slime file into chunks without reading them whole.

use crate::Error;

pub(crate) const BYTE: u8 = 1;
pub(crate) const INT: u8 = 3;
pub(crate) const LONG: u8 = 4;
pub(crate) const BYTE_ARRAY: u8 = 7;
pub(crate) const STRING: u8 = 8;
pub(crate) const LIST: u8 = 9;
pub(crate) const COMPOUND: u8 = 10;
// How deep tags may lie in each other, as in Minecraft.
const DEEPEST: usize = 512;

/// One tag inside a compound with the bytes behind its name.
#[derive(Clone, Copy)]
pub(crate) struct Field<'a> {
    pub id: u8,
    pub name: &'a [u8],
    pub data: &'a [u8],
}

/// Reads big endian values from bytes and never past their end.
pub(crate) struct Bytes<'a>(pub &'a [u8]);

impl<'a> Bytes<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(Error::Damaged)?;
        self.0 = rest;
        Ok(head)
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub fn i32(&mut self) -> Result<i32, Error> {
        let b = self.take(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A length in front of data.
    pub fn size(&mut self) -> Result<usize, Error> {
        usize::try_from(self.i32()?).map_err(|_| Error::Damaged)
    }

    fn name(&mut self) -> Result<&'a [u8], Error> {
        let b = self.take(2)?;
        self.take(usize::from(u16::from_be_bytes([b[0], b[1]])))
    }

    fn array(&mut self, width: usize) -> Result<(), Error> {
        let bytes = self.size()?.checked_mul(width).ok_or(Error::Damaged)?;
        self.take(bytes).map(|_| ())
    }

    // Moves past the data of a tag.
    fn skip(&mut self, id: u8, depth: usize) -> Result<(), Error> {
        if depth > DEEPEST {
            return Err(Error::Damaged);
        }
        match id {
            1 => self.take(1).map(|_| ()),
            2 => self.take(2).map(|_| ()),
            3 | 5 => self.take(4).map(|_| ()),
            4 | 6 => self.take(8).map(|_| ()),
            BYTE_ARRAY => self.array(1),
            STRING => self.name().map(|_| ()),
            LIST => {
                let (of, count) = (self.u8()?, self.i32()?.max(0));
                // A list of nothing takes no bytes whatever its length says.
                for _ in 0..if of == 0 { 0 } else { count } {
                    self.skip(of, depth + 1)?;
                }
                Ok(())
            }
            COMPOUND => loop {
                let of = self.u8()?;
                if of == 0 {
                    return Ok(());
                }
                self.name()?;
                self.skip(of, depth + 1)?;
            },
            11 => self.array(4),
            12 => self.array(8),
            _ => Err(Error::Damaged),
        }
    }

    // The bytes of a tag.
    fn data(&mut self, id: u8) -> Result<&'a [u8], Error> {
        let all = self.0;
        self.skip(id, 0)?;
        Ok(&all[..all.len() - self.0.len()])
    }
}

/// The tags of a compound that starts behind its name.
pub(crate) fn fields(data: &[u8]) -> Result<Vec<Field<'_>>, Error> {
    let mut from = Bytes(data);
    let mut out = Vec::new();
    loop {
        let id = from.u8()?;
        if id == 0 {
            return Ok(out);
        }
        let name = from.name()?;
        let data = from.data(id)?;
        out.push(Field { id, name, data });
    }
}

/// The inside of a saved compound. Nothing for no bytes.
pub(crate) fn root(bytes: &[u8]) -> Result<Option<&[u8]>, Error> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut from = Bytes(bytes);
    if from.u8()? != COMPOUND {
        return Err(Error::Damaged);
    }
    from.name()?;
    from.data(COMPOUND).map(Some)
}

/// The compounds in a list tag.
pub(crate) fn compounds(field: Field<'_>) -> Result<Vec<&[u8]>, Error> {
    let mut from = Bytes(field.data);
    if field.id != LIST {
        return Err(Error::Damaged);
    }
    let (of, count) = (from.u8()?, from.i32()?.max(0));
    if of != COMPOUND {
        return Ok(Vec::new());
    }
    (0..count).map(|_| from.data(COMPOUND)).collect()
}

/// A tag by its name.
pub(crate) fn find<'a>(fields: &[Field<'a>], name: &str) -> Option<Field<'a>> {
    fields.iter().copied().find(|f| f.name == name.as_bytes())
}

/// Builds a saved compound.
pub(crate) struct Writer(Vec<u8>);

impl Writer {
    /// A compound without a name.
    pub fn root() -> Self {
        Self(vec![COMPOUND, 0, 0])
    }

    /// The tags of a compound inside a list.
    pub fn inner() -> Self {
        Self(Vec::new())
    }

    pub fn tag(&mut self, id: u8, name: &str, data: &[u8]) {
        self.0.push(id);
        self.0.extend_from_slice(&(name.len() as u16).to_be_bytes());
        self.0.extend_from_slice(name.as_bytes());
        self.0.extend_from_slice(data);
    }

    pub fn int(&mut self, name: &str, value: i32) {
        self.tag(INT, name, &value.to_be_bytes());
    }

    pub fn text(&mut self, name: &str, value: &str) {
        let mut data = (value.len() as u16).to_be_bytes().to_vec();
        data.extend_from_slice(value.as_bytes());
        self.tag(STRING, name, &data);
    }

    pub fn bytes(&mut self, name: &str, value: &[u8]) {
        let mut data = (value.len() as i32).to_be_bytes().to_vec();
        data.extend_from_slice(value);
        self.tag(BYTE_ARRAY, name, &data);
    }

    /// A list of compounds given by the bytes of their tags.
    pub fn list<T: AsRef<[u8]>>(&mut self, name: &str, of: &[T]) {
        let mut data = vec![if of.is_empty() { 0 } else { COMPOUND }];
        data.extend_from_slice(&(of.len() as i32).to_be_bytes());
        for one in of {
            data.extend_from_slice(one.as_ref());
        }
        self.tag(LIST, name, &data);
    }

    pub fn end(mut self) -> Vec<u8> {
        self.0.push(0);
        self.0
    }
}

use std::fmt;
use std::ops::Range;

use crate::errors::{JsonError, JsonResult, LinePosition, json_err, json_error};
use crate::number_decoder::AbstractNumberDecoder;
use crate::progress::{CheckedError, Progress};
use crate::string_decoder::{AbstractStringDecoder, Tape};

#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Peek(u8);

#[allow(non_upper_case_globals)] // while testing
impl Peek {
    pub const Null: Self = Self(b'n');
    pub const True: Self = Self(b't');
    pub const False: Self = Self(b'f');
    pub const Minus: Self = Self(b'-');
    pub const Infinity: Self = Self(b'I');
    pub const NaN: Self = Self(b'N');
    pub const String: Self = Self(b'"');
    pub const Array: Self = Self(b'[');
    pub const Object: Self = Self(b'{');
}

impl fmt::Debug for Peek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            b'n' => write!(f, "Null"),
            b't' => write!(f, "True"),
            b'f' => write!(f, "False"),
            b'-' => write!(f, "Minus"),
            b'I' => write!(f, "Infinity"),
            b'N' => write!(f, "NaN"),
            b'"' => write!(f, "String"),
            b'[' => write!(f, "Array"),
            b'{' => write!(f, "Object"),
            _ => write!(f, "Peek({:?})", self.0 as char),
        }
    }
}

impl Peek {
    pub const fn new(next: u8) -> Self {
        Self(next)
    }

    pub const fn is_num(self) -> bool {
        self.0.is_ascii_digit() || matches!(self, Self::Minus | Self::Infinity | Self::NaN)
    }

    pub const fn into_inner(self) -> u8 {
        self.0
    }
}

static TRUE_REST: [u8; 3] = *b"rue";
static FALSE_REST: [u8; 4] = *b"alse";
static NULL_REST: [u8; 3] = *b"ull";
static NAN_REST: [u8; 2] = *b"aN";
static INFINITY_REST: [u8; 7] = *b"nfinity";

#[derive(Debug, Clone)]
pub(crate) struct Parser<'j> {
    data: &'j [u8],
    pub index: usize,
}

// Keep a single grammar. Ordinary calls use a zero-sized scanner with no budget.
pub(crate) trait Whitespace {
    type Error: From<JsonError>;

    fn skip(&mut self, parser: &mut Parser<'_>) -> Result<Option<u8>, Self::Error>;
}

impl Whitespace for () {
    type Error = JsonError;

    #[inline]
    fn skip(&mut self, parser: &mut Parser<'_>) -> JsonResult<Option<u8>> {
        Ok(parser.eat_whitespace(parser.data.len()))
    }
}

impl<E, F: FnMut(usize) -> Result<(), E>> Whitespace for Progress<F> {
    type Error = CheckedError<E>;

    #[inline]
    fn skip(&mut self, parser: &mut Parser<'_>) -> Result<Option<u8>, Self::Error> {
        parser.eat_whitespace_checked(self)
    }
}

impl<'j> Parser<'j> {
    pub fn new(data: &'j [u8]) -> Self {
        Self { data, index: 0 }
    }

    #[allow(dead_code)]
    pub fn slice(&self, range: Range<usize>) -> Option<&[u8]> {
        self.data.get(range)
    }

    pub fn current_position(&self) -> LinePosition {
        LinePosition::find(self.data, self.index)
    }

    pub fn peek(&mut self) -> JsonResult<Peek> {
        self.peek_with(&mut ())
    }

    pub(crate) fn peek_with<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<Peek, W::Error> {
        if let Some(next) = whitespace.skip(self)? {
            Ok(Peek::new(next))
        } else {
            Err(json_error!(EofWhileParsingValue, self.index).into())
        }
    }

    pub fn array_first(&mut self) -> JsonResult<Option<Peek>> {
        self.array_first_with(&mut ())
    }

    pub(crate) fn array_first_with<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<Option<Peek>, W::Error> {
        self.index += 1;
        if let Some(next) = whitespace.skip(self)? {
            if next == b']' {
                self.index += 1;
                Ok(None)
            } else {
                Ok(Some(Peek::new(next)))
            }
        } else {
            Err(json_error!(EofWhileParsingList, self.index).into())
        }
    }

    pub fn array_step(&mut self) -> JsonResult<Option<Peek>> {
        self.array_step_with(&mut ())
    }

    pub(crate) fn array_step_with<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<Option<Peek>, W::Error> {
        if let Some(next) = whitespace.skip(self)? {
            match next {
                b',' => {
                    self.index += 1;
                    let next = self.array_peek(whitespace)?;
                    if next.is_none() {
                        Err(json_error!(TrailingComma, self.index).into())
                    } else {
                        Ok(next)
                    }
                }
                b']' => {
                    self.index += 1;
                    Ok(None)
                }
                _ => Err(json_error!(ExpectedListCommaOrEnd, self.index).into()),
            }
        } else {
            Err(json_error!(EofWhileParsingList, self.index).into())
        }
    }

    pub fn object_first<'t, D: AbstractStringDecoder<'t, 'j>>(
        &mut self,
        tape: &'t mut Tape,
    ) -> JsonResult<Option<D::Output>>
    where
        'j: 't,
    {
        if self.object_first_start(&mut ())? {
            self.object_key::<D>(tape).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn object_first_start<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<bool, W::Error> {
        self.index += 1;
        if let Some(next) = whitespace.skip(self)? {
            match next {
                b'"' => Ok(true),
                b'}' => {
                    self.index += 1;
                    Ok(false)
                }
                _ => Err(json_error!(KeyMustBeAString, self.index).into()),
            }
        } else {
            Err(json_error!(EofWhileParsingObject, self.index).into())
        }
    }

    pub fn object_step<'t, D: AbstractStringDecoder<'t, 'j>>(
        &mut self,
        tape: &'t mut Tape,
    ) -> JsonResult<Option<D::Output>>
    where
        'j: 't,
    {
        if self.object_step_start(&mut ())? {
            self.object_key::<D>(tape).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn object_step_start<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<bool, W::Error> {
        if let Some(next) = whitespace.skip(self)? {
            match next {
                b',' => {
                    self.index += 1;
                    match whitespace.skip(self)? {
                        Some(b'"') => Ok(true),
                        Some(b'}') => Err(json_error!(TrailingComma, self.index).into()),
                        Some(_) => Err(json_error!(KeyMustBeAString, self.index).into()),
                        None => Err(json_error!(EofWhileParsingValue, self.index).into()),
                    }
                }
                b'}' => {
                    self.index += 1;
                    Ok(false)
                }
                _ => Err(json_error!(ExpectedObjectCommaOrEnd, self.index).into()),
            }
        } else {
            Err(json_error!(EofWhileParsingObject, self.index).into())
        }
    }

    pub fn finish(&mut self) -> JsonResult<()> {
        self.finish_with(&mut ())
    }

    pub(crate) fn finish_with<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<(), W::Error> {
        if whitespace.skip(self)?.is_none() {
            Ok(())
        } else {
            Err(json_error!(TrailingCharacters, self.index).into())
        }
    }

    pub fn consume_true(&mut self) -> JsonResult<()> {
        self.consume_ident(TRUE_REST)
    }

    pub fn consume_false(&mut self) -> JsonResult<()> {
        self.consume_ident(FALSE_REST)
    }

    pub fn consume_null(&mut self) -> JsonResult<()> {
        self.consume_ident(NULL_REST)
    }

    pub fn consume_string<'t, D: AbstractStringDecoder<'t, 'j>>(
        &mut self,
        tape: &'t mut Tape,
        allow_partial: bool,
    ) -> JsonResult<D::Output>
    where
        'j: 't,
    {
        let (output, index) = D::decode(self.data, self.index, tape, allow_partial)?;
        self.index = index;
        Ok(output)
    }

    pub fn consume_number<D: AbstractNumberDecoder>(
        &mut self,
        first: u8,
        allow_inf_nan: bool,
    ) -> JsonResult<D> {
        let (output, index) = D::decode(self.data, self.index, first, allow_inf_nan)?;
        self.index = index;
        Ok(output)
    }

    /// private method to get an object key, then consume the colon which should follow
    fn object_key<'t, D: AbstractStringDecoder<'t, 'j>>(
        &mut self,
        tape: &'t mut Tape,
    ) -> JsonResult<D::Output>
    where
        'j: 't,
    {
        let (output, index) = D::decode(self.data, self.index, tape, false)?;
        self.index = index;
        self.object_key_colon(&mut ())?;
        Ok(output)
    }

    pub(crate) fn object_key_colon<W: Whitespace>(
        &mut self,
        whitespace: &mut W,
    ) -> Result<(), W::Error> {
        if let Some(next) = whitespace.skip(self)? {
            if next == b':' {
                self.index += 1;
                Ok(())
            } else {
                Err(json_error!(ExpectedColon, self.index).into())
            }
        } else {
            Err(json_error!(EofWhileParsingObject, self.index).into())
        }
    }

    fn consume_ident<const SIZE: usize>(&mut self, expected: [u8; SIZE]) -> JsonResult<()> {
        self.index = consume_ident(self.data, self.index, expected)?;
        Ok(())
    }

    fn array_peek<W: Whitespace>(&mut self, whitespace: &mut W) -> Result<Option<Peek>, W::Error> {
        if let Some(next) = whitespace.skip(self)? {
            match next {
                b']' => Ok(None),
                _ => Ok(Some(Peek::new(next))),
            }
        } else {
            Err(json_error!(EofWhileParsingValue, self.index).into())
        }
    }

    fn eat_whitespace_checked<E, F: FnMut(usize) -> Result<(), E>>(
        &mut self,
        progress: &mut Progress<F>,
    ) -> Result<Option<u8>, CheckedError<E>> {
        loop {
            let start = self.index;
            let end = start
                .saturating_add(progress.remaining())
                .min(self.data.len());
            let next = self.eat_whitespace(end);
            if self.index != start {
                progress.charge(self.index - start)?;
            }
            if next.is_some() || end == self.data.len() {
                return Ok(next);
            }
        }
    }

    fn eat_whitespace(&mut self, end: usize) -> Option<u8> {
        while let Some(next) = self.data[..end].get(self.index) {
            match next {
                b' ' | b'\r' | b'\t' | b'\n' => self.index += 1,
                _ => return Some(*next),
            }
        }
        None
    }
}

pub(crate) fn consume_infinity(data: &[u8], index: usize) -> JsonResult<usize> {
    consume_ident(data, index, INFINITY_REST)
}

pub(crate) fn consume_nan(data: &[u8], index: usize) -> JsonResult<usize> {
    consume_ident(data, index, NAN_REST)
}

fn consume_ident<const SIZE: usize>(
    data: &[u8],
    mut index: usize,
    expected: [u8; SIZE],
) -> JsonResult<usize> {
    match data.get(index + 1..=index + SIZE) {
        Some(s) if s == expected => Ok(index + SIZE + 1),
        // TODO very sadly iterating over expected cause extra branches in the generated assembly
        //   and is significantly slower than just returning an error
        _ => {
            index += 1;
            for c in &expected {
                match data.get(index) {
                    Some(v) if v == c => index += 1,
                    Some(_) => return json_err!(ExpectedSomeIdent, index),
                    _ => break,
                }
            }
            json_err!(EofWhileParsingValue, index)
        }
    }
}

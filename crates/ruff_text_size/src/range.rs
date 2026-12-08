use cmp::Ordering;

use {
    crate::TextSize,
    std::{
        cmp, fmt,
        ops::{Add, AddAssign, Bound, Index, IndexMut, Range, RangeBounds, Sub, SubAssign},
    },
};

#[doc = " A range in text, represented as a pair of [`TextSize`][struct@TextSize]."]
#[doc = ""]
#[doc = " It is a logic error for `start` to be greater than `end`."]
#[derive(Default, Copy, Clone, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "get-size", derive(get_size2::GetSize))]
pub struct TextRange {
    start: TextSize,
    end: TextSize,
}

impl fmt::Debug for TextRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.start().raw, self.end().raw)
    }
}

impl TextRange {
    #[doc = " Creates a new `TextRange` with the given `start` and `end` (`start..end`)."]
    #[doc = ""]
    #[doc = " # Panics"]
    #[doc = ""]
    #[doc = " Panics if `end < start`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let start = TextSize::from(5);"]
    #[doc = " let end = TextSize::from(10);"]
    #[doc = " let range = TextRange::new(start, end);"]
    #[doc = ""]
    #[doc = " assert_eq!(range.start(), start);"]
    #[doc = " assert_eq!(range.end(), end);"]
    #[doc = " assert_eq!(range.len(), end - start);"]
    #[doc = " ```"]
    #[inline]
    #[track_caller]
    pub const fn new(start: TextSize, end: TextSize) -> TextRange {
        assert!(start.raw <= end.raw);
        TextRange { start, end }
    }

    #[doc = " Create a new `TextRange` with the given `offset` and `len` (`offset..offset + len`)."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let text = \"0123456789\";"]
    #[doc = ""]
    #[doc = " let offset = TextSize::from(2);"]
    #[doc = " let length = TextSize::from(5);"]
    #[doc = " let range = TextRange::at(offset, length);"]
    #[doc = ""]
    #[doc = " assert_eq!(range, TextRange::new(offset, offset + length));"]
    #[doc = " assert_eq!(&text[range], \"23456\")"]
    #[doc = " ```"]
    #[inline]
    pub fn at(offset: TextSize, len: TextSize) -> TextRange {
        TextRange::new(offset, offset + len)
    }

    #[doc = " Create a zero-length range at the specified offset (`offset..offset`)."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let point: TextSize;"]
    #[doc = " # point = TextSize::from(3);"]
    #[doc = " let range = TextRange::empty(point);"]
    #[doc = " assert!(range.is_empty());"]
    #[doc = " assert_eq!(range, TextRange::new(point, point));"]
    #[doc = " ```"]
    #[inline]
    pub fn empty(offset: TextSize) -> TextRange {
        TextRange {
            start: offset,
            end: offset,
        }
    }

    #[doc = " Create a range up to the given end (`..end`)."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let point: TextSize;"]
    #[doc = " # point = TextSize::from(12);"]
    #[doc = " let range = TextRange::up_to(point);"]
    #[doc = ""]
    #[doc = " assert_eq!(range.len(), point);"]
    #[doc = " assert_eq!(range, TextRange::new(0.into(), point));"]
    #[doc = " assert_eq!(range, TextRange::at(0.into(), point));"]
    #[doc = " ```"]
    #[inline]
    pub fn up_to(end: TextSize) -> TextRange {
        TextRange {
            start: 0.into(),
            end,
        }
    }
}

#[doc = " Identity methods."]
impl TextRange {
    #[doc = " The start point of this range."]
    #[inline]
    pub const fn start(self) -> TextSize {
        self.start
    }

    #[doc = " The end point of this range."]
    #[inline]
    pub const fn end(self) -> TextSize {
        self.end
    }

    #[doc = " The size of this range."]
    #[inline]
    pub const fn len(self) -> TextSize {
        TextSize {
            raw: self.end().raw - self.start().raw,
        }
    }

    #[doc = " Check if this range is empty."]
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start().raw == self.end().raw
    }
}

#[doc = " Manipulation methods."]
impl TextRange {
    #[doc = " Check if this range contains an offset."]
    #[doc = ""]
    #[doc = " The end index is considered excluded."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let (start, end): (TextSize, TextSize);"]
    #[doc = " # start = 10.into(); end = 20.into();"]
    #[doc = " let range = TextRange::new(start, end);"]
    #[doc = " assert!(range.contains(start));"]
    #[doc = " assert!(!range.contains(end));"]
    #[doc = " ```"]
    #[inline]
    pub fn contains(self, offset: TextSize) -> bool {
        self.start() <= offset && offset < self.end()
    }

    #[doc = " Check if this range contains an offset."]
    #[doc = ""]
    #[doc = " The end index is considered included."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let (start, end): (TextSize, TextSize);"]
    #[doc = " # start = 10.into(); end = 20.into();"]
    #[doc = " let range = TextRange::new(start, end);"]
    #[doc = " assert!(range.contains_inclusive(start));"]
    #[doc = " assert!(range.contains_inclusive(end));"]
    #[doc = " ```"]
    #[inline]
    pub fn contains_inclusive(self, offset: TextSize) -> bool {
        self.start() <= offset && offset <= self.end()
    }

    #[doc = " Check if this range completely contains another range."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " let larger = TextRange::new(0.into(), 20.into());"]
    #[doc = " let smaller = TextRange::new(5.into(), 15.into());"]
    #[doc = " assert!(larger.contains_range(smaller));"]
    #[doc = " assert!(!smaller.contains_range(larger));"]
    #[doc = ""]
    #[doc = " // a range always contains itself"]
    #[doc = " assert!(larger.contains_range(larger));"]
    #[doc = " assert!(smaller.contains_range(smaller));"]
    #[doc = " ```"]
    #[inline]
    pub fn contains_range(self, other: TextRange) -> bool {
        self.start() <= other.start() && other.end() <= self.end()
    }

    #[doc = " The range covered by both ranges, if it exists."]
    #[doc = " If the ranges touch but do not overlap, the output range is empty."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " assert_eq!("]
    #[doc = "     TextRange::intersect("]
    #[doc = "         TextRange::new(0.into(), 10.into()),"]
    #[doc = "         TextRange::new(5.into(), 15.into()),"]
    #[doc = "     ),"]
    #[doc = "     Some(TextRange::new(5.into(), 10.into())),"]
    #[doc = " );"]
    #[doc = " ```"]
    #[inline]
    pub fn intersect(self, other: TextRange) -> Option<TextRange> {
        let start = cmp::max(self.start(), other.start());
        let end = cmp::min(self.end(), other.end());
        if end < start {
            return None;
        }
        Some(TextRange::new(start, end))
    }

    #[doc = " Extends the range to cover `other` as well."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " assert_eq!("]
    #[doc = "     TextRange::cover("]
    #[doc = "         TextRange::new(0.into(), 5.into()),"]
    #[doc = "         TextRange::new(15.into(), 20.into()),"]
    #[doc = "     ),"]
    #[doc = "     TextRange::new(0.into(), 20.into()),"]
    #[doc = " );"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn cover(self, other: TextRange) -> TextRange {
        let start = cmp::min(self.start(), other.start());
        let end = cmp::max(self.end(), other.end());
        TextRange::new(start, end)
    }

    #[doc = " Extends the range to cover `other` offsets as well."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " assert_eq!("]
    #[doc = "     TextRange::empty(0.into()).cover_offset(20.into()),"]
    #[doc = "     TextRange::new(0.into(), 20.into()),"]
    #[doc = " )"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn cover_offset(self, offset: TextSize) -> TextRange {
        self.cover(TextRange::empty(offset))
    }

    #[doc = " Add an offset to this range."]
    #[doc = ""]
    #[doc = " Note that this is not appropriate for changing where a `TextRange` is"]
    #[doc = " within some string; rather, it is for changing the reference anchor"]
    #[doc = " that the `TextRange` is measured against."]
    #[doc = ""]
    #[doc = " The unchecked version (`Add::add`) will _always_ panic on overflow,"]
    #[doc = " in contrast to primitive integers, which check in debug mode only."]
    #[inline]
    pub fn checked_add(self, offset: TextSize) -> Option<TextRange> {
        Some(TextRange {
            start: self.start.checked_add(offset)?,
            end: self.end.checked_add(offset)?,
        })
    }

    #[doc = " Subtract an offset from this range."]
    #[doc = ""]
    #[doc = " Note that this is not appropriate for changing where a `TextRange` is"]
    #[doc = " within some string; rather, it is for changing the reference anchor"]
    #[doc = " that the `TextRange` is measured against."]
    #[doc = ""]
    #[doc = " The unchecked version (`Sub::sub`) will _always_ panic on overflow,"]
    #[doc = " in contrast to primitive integers, which check in debug mode only."]
    #[inline]
    fn checked_sub(self, offset: TextSize) -> Option<TextRange> {
        Some(TextRange {
            start: self.start.checked_sub(offset)?,
            end: self.end.checked_sub(offset)?,
        })
    }

    #[doc = " Relative order of the two ranges (overlapping ranges are considered"]
    #[doc = " equal)."]
    #[doc = ""]
    #[doc = ""]
    #[doc = " This is useful when, for example, binary searching an array of disjoint"]
    #[doc = " ranges."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::*;"]
    #[doc = " # use std::cmp::Ordering;"]
    #[doc = ""]
    #[doc = " let a = TextRange::new(0.into(), 3.into());"]
    #[doc = " let b = TextRange::new(4.into(), 5.into());"]
    #[doc = " assert_eq!(a.ordering(b), Ordering::Less);"]
    #[doc = ""]
    #[doc = " let a = TextRange::new(0.into(), 3.into());"]
    #[doc = " let b = TextRange::new(3.into(), 5.into());"]
    #[doc = " assert_eq!(a.ordering(b), Ordering::Less);"]
    #[doc = ""]
    #[doc = " let a = TextRange::new(0.into(), 3.into());"]
    #[doc = " let b = TextRange::new(2.into(), 5.into());"]
    #[doc = " assert_eq!(a.ordering(b), Ordering::Equal);"]
    #[doc = ""]
    #[doc = " let a = TextRange::new(0.into(), 3.into());"]
    #[doc = " let b = TextRange::new(2.into(), 2.into());"]
    #[doc = " assert_eq!(a.ordering(b), Ordering::Equal);"]
    #[doc = ""]
    #[doc = " let a = TextRange::new(2.into(), 3.into());"]
    #[doc = " let b = TextRange::new(2.into(), 2.into());"]
    #[doc = " assert_eq!(a.ordering(b), Ordering::Greater);"]
    #[doc = " ```"]
    #[inline]
    pub fn ordering(self, other: TextRange) -> Ordering {
        if self.end() <= other.start() {
            Ordering::Less
        } else if other.end() <= self.start() {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }

    #[doc = " Returns a new range with the start offset set to the"]
    #[doc = " value given and the end offset unchanged from this"]
    #[doc = " range."]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " When `offset > self.end()`."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " let new = range.with_start(TextSize::from(8));"]
    #[doc = " assert_eq!(new, TextRange::new(TextSize::from(8), TextSize::from(10)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn with_start(&self, offset: TextSize) -> TextRange {
        TextRange::new(offset, self.end())
    }

    #[doc = " Returns a new range with the end offset set to the"]
    #[doc = " value given and the start offset unchanged from this"]
    #[doc = " range."]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " When `offset < self.start()`."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " let new = range.with_end(TextSize::from(8));"]
    #[doc = " assert_eq!(new, TextRange::new(TextSize::from(5), TextSize::from(8)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn with_end(&self, offset: TextSize) -> TextRange {
        TextRange::new(self.start(), offset)
    }

    #[doc = " Subtracts an offset from the start position."]
    #[doc = ""]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `start - amount` is less than zero."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " assert_eq!(range.sub_start(TextSize::from(2)), TextRange::new(TextSize::from(3), TextSize::from(10)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn sub_start(&self, amount: TextSize) -> TextRange {
        TextRange::new(self.start() - amount, self.end())
    }

    #[doc = " Adds an offset to the start position."]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `start + amount > end`"]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " assert_eq!(range.add_start(TextSize::from(3)), TextRange::new(TextSize::from(8), TextSize::from(10)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn add_start(&self, amount: TextSize) -> TextRange {
        TextRange::new(self.start() + amount, self.end())
    }

    #[doc = " Subtracts an offset from the end position."]
    #[doc = ""]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `end - amount < 0` or `end - amount < start`"]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " assert_eq!(range.sub_end(TextSize::from(2)), TextRange::new(TextSize::from(5), TextSize::from(8)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn sub_end(&self, amount: TextSize) -> TextRange {
        TextRange::new(self.start(), self.end() - amount)
    }

    #[doc = " Adds an offset to the end position."]
    #[doc = ""]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `end + amount > u32::MAX`"]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = ""]
    #[doc = " let range = TextRange::new(TextSize::from(5), TextSize::from(10));"]
    #[doc = " assert_eq!(range.add_end(TextSize::from(2)), TextRange::new(TextSize::from(5), TextSize::from(12)));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn add_end(&self, amount: TextSize) -> TextRange {
        TextRange::new(self.start(), self.end() + amount)
    }
}

#[doc = " Conversion methods."]
impl TextRange {
    #[doc = " A convenience routine for converting this range to a"]
    #[doc = " standard library range that satisfies the `RangeBounds`"]
    #[doc = " trait."]
    #[doc = ""]
    #[doc = " This is also available as a `From` trait implementation,"]
    #[doc = " but this method avoids the need to specify types to help"]
    #[doc = " inference."]
    #[inline]
    #[must_use]
    pub fn to_std_range(&self) -> Range<usize> {
        (*self).into()
    }
}

impl Index<TextRange> for str {
    type Output = str;
    #[inline]
    fn index(&self, index: TextRange) -> &str {
        &self[Range::<usize>::from(index)]
    }
}

impl Index<TextRange> for String {
    type Output = str;
    #[inline]
    fn index(&self, index: TextRange) -> &str {
        &self[Range::<usize>::from(index)]
    }
}

impl IndexMut<TextRange> for str {
    #[inline]
    fn index_mut(&mut self, index: TextRange) -> &mut str {
        &mut self[Range::<usize>::from(index)]
    }
}

impl IndexMut<TextRange> for String {
    #[inline]
    fn index_mut(&mut self, index: TextRange) -> &mut str {
        &mut self[Range::<usize>::from(index)]
    }
}

impl RangeBounds<TextSize> for TextRange {
    fn start_bound(&self) -> Bound<&TextSize> {
        Bound::Included(&self.start)
    }

    fn end_bound(&self) -> Bound<&TextSize> {
        Bound::Excluded(&self.end)
    }
}

impl From<Range<TextSize>> for TextRange {
    #[inline]
    fn from(r: Range<TextSize>) -> Self {
        TextRange::new(r.start, r.end)
    }
}

impl<T> From<TextRange> for Range<T>
where
    T: From<TextSize>,
{
    #[inline]
    fn from(r: TextRange) -> Self {
        r.start().into()..r.end().into()
    }
}

macro_rules! ops {
    (impl $Op:ident for TextRange by fn $f:ident = $op:tt) => {
        impl $Op<&TextSize> for TextRange {
            type Output = TextRange;
            #[inline]
            fn $f(self, other: &TextSize) -> TextRange {
                self $op *other
            }
        }
        impl<T> $Op<T> for &TextRange
        where
            TextRange: $Op<T, Output=TextRange>,
        {
            type Output = TextRange;
            #[inline]
            fn $f(self, other: T) -> TextRange {
                *self $op other
            }
        }
    };
}

impl Add<TextSize> for TextRange {
    type Output = TextRange;
    #[inline]
    fn add(self, offset: TextSize) -> TextRange {
        self.checked_add(offset)
            .expect("TextRange +offset overflowed")
    }
}

impl Sub<TextSize> for TextRange {
    type Output = TextRange;
    #[inline]
    fn sub(self, offset: TextSize) -> TextRange {
        self.checked_sub(offset)
            .expect("TextRange -offset overflowed")
    }
}

ops!(impl Add for TextRange by fn add = +);
ops!(impl Sub for TextRange by fn sub = -);

impl<A> AddAssign<A> for TextRange
where
    TextRange: Add<A, Output = TextRange>,
{
    #[inline]
    fn add_assign(&mut self, rhs: A) {
        *self = *self + rhs;
    }
}

impl<S> SubAssign<S> for TextRange
where
    TextRange: Sub<S, Output = TextRange>,
{
    #[inline]
    fn sub_assign(&mut self, rhs: S) {
        *self = *self - rhs;
    }
}

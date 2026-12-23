use std::borrow::Cow;

use object::{
  Architecture, File, Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget,
  SymbolIndex, SymbolSection,
  coff::{CoffHeader, CoffRelocationIterator},
  pe::{AnonObjectHeaderBigobj, ImageFileHeader, RelocationType},
  read::coff::CoffFile,
};

use crate::{
  Executable, WriteFnResult,
  coffr::{arch::link_binary, cache::LinkerTransaction},
  transaction::MemoryTransaction,
};

pub mod arch;
pub mod cache;
pub mod gp;

pub struct CoFFR<'a, T: CoffHeader + ?Sized> {
  pub file: CoffFile<'a, &'a [u8], T>,
}

pub trait SaJITCoffType {
  type Header: CoffHeader;

  fn parse<'a>(bin: &'a [u8]) -> Result<CoFFR<'a, Self::Header>, CoFFRError>;
}

pub struct SaJITCoffNormal;

impl SaJITCoffType for SaJITCoffNormal {
  type Header = ImageFileHeader;

  fn parse<'a>(bin: &'a [u8]) -> Result<CoFFR<'a, Self::Header>, CoFFRError> {
    match File::parse(bin)? {
      File::Coff(file) => return Ok(CoFFR { file }),
      _ => return Err(CoFFRError::InvalidObject),
    };
  }
}

pub struct SaJITCoffBig;

impl SaJITCoffType for SaJITCoffBig {
  type Header = AnonObjectHeaderBigobj;

  fn parse<'a>(bin: &'a [u8]) -> Result<CoFFR<'a, Self::Header>, CoFFRError> {
    match File::parse(bin)? {
      File::CoffBig(file) => return Ok(CoFFR { file }),
      _ => return Err(CoFFRError::InvalidObject),
    };
  }
}

impl<'a, T: CoffHeader> CoFFR<'a, T> {
  pub fn new(bin: &'a [u8]) -> Result<CoFFR<'a, ImageFileHeader>, CoFFRError> {
    Self::new_with::<SaJITCoffNormal>(bin)
  }

  pub fn new_with<E: SaJITCoffType>(bin: &'a [u8]) -> Result<CoFFR<'a, E::Header>, CoFFRError> {
    E::parse(bin)
  }

  pub fn link<'memory, 'output, 'data, R>(
    &'data self,
    resolve: &'output R,
    memory: MemoryTransaction<'memory>,
    vect: LinkerTransaction<'output>,
  ) -> Result<impl Iterator<Item = Result<(Name<'data>, u64), CoFFRError>> + 'output, CoFFRError>
  where
    // 'output describes the life of output stream
    // 'data is the life of the main structure
    // 'memory is the life of the memory executable
    //
    // For output, 'data must outlive 'output
    // 'memory ONLY needs to be valid until this function invocation
    'data: 'output,
    R: Fn(Name<'data>) -> u64 + 'output,
  {
    // Validate .bss, .data
    for section in self.file.sections() {
      let name = section.name_bytes()?;

      if is_coff_section(name, b".bss") || is_coff_section(name, b".data") {
        if section.compressed_data()?.uncompressed_size != 0 {
          return Err(CoFFRError::NonEmptyDataOrBss);
        }
      }
    }

    let arch = match self.file.architecture() {
      Architecture::Aarch64 => Arch::Arm64,
      Architecture::X86_64 => Arch::X64,
      Architecture::I386 => Arch::X86,
      arch => unreachable!("Unsupported COFF Architecture: {arch:?}"),
    };

    link_binary(
      memory,
      &self.file,
      arch,
      self
        .file
        .symbols()
        .map(|x| resolve_symbol(&self.file, x.index(), resolve)),
      vect,
      resolve,
    )
  }
}

fn resolve_symbol<'a, H: 'a + CoffHeader, R>(
  file: &'a CoffFile<'a, &'a [u8], H>,
  idx: SymbolIndex,
  resolve: &R,
) -> Result<Symbol<'a>, CoFFRError>
where
  R: Fn(Name<'a>) -> u64,
{
  let symbol = file.symbol_by_index(idx)?;
  let name_bytes = symbol.name_bytes()?;
  let name = str::from_utf8(name_bytes).map_or_else(|_| Name::Bytes(name_bytes), Name::UTF8);

  let resolved = match symbol.section() {
    SymbolSection::Absolute => Ok(Resolved::Absolute(symbol.address())),
    SymbolSection::None => Err(CoFFRError::InvalidObject),
    SymbolSection::Undefined => Ok(Resolved::Absolute(resolve(name))),
    SymbolSection::Section(id) => {
      let section = file.section_by_index(id)?;
      let name_bytes = section.name_bytes()?;
      let idx = classify_section(name_bytes, id.0).ok_or(CoFFRError::SymbolOutsideTextData)?;
      Ok(Resolved::Section {
        idx,
        offset: symbol.address(),
      })
    }
    SymbolSection::Common => unimplemented!("SaJIT cannot use Common Sections"),
    e => unimplemented!("Unsupported SymbolSection: {e:?}"),
  };

  Ok(Symbol {
    name,
    resolved: resolved?,
  })
}

fn relocparser<
  'output,
  'data: 'output,
  T: 'output + CoffHeader,
  R: Fn(Name<'data>) -> u64 + 'output,
>(
  file: &'data CoffFile<'data, &'data [u8], T>,
  relocation: CoffRelocationIterator<'data, 'data, &'data [u8], T>,
  resolve: &'output R,
) -> impl Iterator<Item = Result<Relocation, CoFFRError>> + 'output {
  relocation.map(|(offset, reloc)| {
    let symbol = match reloc.target() {
      RelocationTarget::Absolute => ABS_RESOLVED,
      RelocationTarget::Symbol(idx) => resolve_symbol(file, idx, resolve)?.resolved,
      RelocationTarget::Section(idx) => {
        let name = file.section_by_index(idx)?.name_bytes()?;

        let idx = classify_section(name, idx.0).ok_or(CoFFRError::RelocsOutsideTextData)?;
        Resolved::Section { idx, offset: 0 }
      }

      e => unimplemented!("Unsupported {e:?}"),
    };

    let reloctype = match reloc.flags() {
      RelocationFlags::Coff { typ } => typ,
      e => unimplemented!("Unsupported: {e:?}"),
    };

    Ok(Relocation {
      position_offset: offset,
      typ: reloctype,
      symbol,
    })
  })
}

#[inline]
pub(crate) fn is_coff_section(name: &[u8], base: &[u8]) -> bool {
  name == base || (name.starts_with(base) && name.get(base.len()) == Some(&b'$'))
}

#[inline]
pub(crate) fn is_tracked_section(name: &[u8]) -> bool {
  is_coff_section(name, b".text") || is_coff_section(name, b".rdata")
}

#[inline]
pub(crate) fn classify_section(name: &[u8], id: usize) -> Option<SectionIdx> {
  if is_coff_section(name, b".text") {
    Some(SectionIdx::Text(id))
  } else if is_coff_section(name, b".rdata") {
    Some(SectionIdx::RData(id))
  } else {
    None
  }
}

#[derive(Debug)]
pub enum CoFFRError {
  ConvertU32Err,
  OptionNull,
  SymbolOutsideTextData,
  RelocsOutsideTextData,
  NonEmptyDataOrBss,
  InvalidObject,
  UnderSized,
  UnknownRelocation(RelocationType),
  Arm64AlignmentError(u64, u64),
  // offset, width
  RelocationOverflow(u64, u64),
  Object(object::Error),
}

impl From<object::Error> for CoFFRError {
  fn from(value: object::Error) -> Self {
    Self::Object(value)
  }
}

pub struct Section<'a, T>
where
  T: Iterator<Item = Result<Relocation, CoFFRError>> + 'a,
{
  pub data: Cow<'a, [u8]>,
  pub align: u64,
  pub relocations: T,
}

impl<'a, T> std::fmt::Debug for Section<'a, T>
where
  T: Iterator<Item = Result<Relocation, CoFFRError>>,
{
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Section")
      .field("data", &self.data)
      .field("align", &self.align)
      .finish_non_exhaustive()
  }
}

const ABS_RESOLVED: Resolved = Resolved::Absolute(0);

#[derive(Debug, Clone, Copy)]
pub enum Arch {
  Arm64,
  X64,
  X86,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Name<'a> {
  UTF8(&'a str),
  Bytes(&'a [u8]),
}

#[derive(Debug, Clone, Copy)]
pub struct Symbol<'a> {
  pub name: Name<'a>,
  pub resolved: Resolved,
}

#[derive(Debug, Clone, Copy)]
pub enum Resolved {
  Absolute(u64),
  Section { idx: SectionIdx, offset: u64 },
}

#[derive(Debug, Clone, Copy)]
pub enum SectionIdx {
  Text(usize),
  RData(usize),
}

#[derive(Debug, Clone, Copy)]
pub struct Relocation {
  pub typ: RelocationType,

  // P
  pub position_offset: u64,
  // S
  pub symbol: Resolved,
  // A <-- To fetch later
}

pub(crate) trait Resultify {
  type T;
  type E;
  fn resultify(self) -> Result<Self::T, Self::E>;
}

impl Resultify for WriteFnResult {
  type E = CoFFRError;
  type T = *const Executable;

  fn resultify(self) -> Result<Self::T, Self::E> {
    match self {
      Self::Executable(x) => Ok(x),
      Self::OutOfSlab => Err(CoFFRError::UnderSized),
    }
  }
}

impl<T> Resultify for Option<T> {
  type E = CoFFRError;
  type T = T;

  fn resultify(self) -> Result<Self::T, Self::E> {
    match self {
      Some(x) => Ok(x),
      _ => Err(CoFFRError::OptionNull),
    }
  }
}

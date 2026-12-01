//! Creating LTO-7 Type M ("M8", 9 TB) cartridges in LTO-8 drives.
//!
//! Per the IBM LTO SCSI Reference (GA32-0928-06):
//! - A cartridge is *Type M eligible* (2.1.256) when it "meets the definition of a new
//!   cartridge". The drive decides; the definition is not published. Annex E.2 says "new and
//!   has not been used yet", but a cartridge that has only been initialized can still qualify,
//!   and one with real use does not.
//! - MP 30h[44h] Preferred Cartridge Type (6.6.21.5.4) holds the preferred density for Ultrium
//!   7 DATA media (78h): 5Ch (the default) or 5Dh. An eligible cartridge gets it when it is
//!   initialized: FORMAT MEDIUM, or a write of block 0 of a single-partition volume. The page
//!   goes back to its saved values when the cartridge is unloaded.
//! - REPORT DENSITY SUPPORT with MEDIA=1 (5.2.26.1.1) lists 5Dh for an LTO-7 cartridge only if
//!   it is eligible, and possibly only while the preference is 5Dh: with the default preference
//!   an eligible cartridge may report 5Ch alone.
//!
//! So [`m8_status`] asks with the preference set to 5Dh, and puts the preference back. Nothing
//! is written to the cartridge. Conversion cannot be undone, and only LTO-8 drives can read
//! or write an M8 cartridge.

use ltoarc_scsi::density::{medium_type, DensityDescriptor, LTO7, LTO7_M8};

use crate::{Error, Generation, PartitionLayout, Result, TapeDrive};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum M8Status {
    Eligible,
    AlreadyM8,
    NotEligible(String),
}

/// Whether the cartridge loaded in `drive` is an M8, or could become one. Asking may set the
/// drive's preferred density for LTO-7 cartridges to M8 for a moment; it is put back before
/// this returns (also on errors), and nothing is written to the cartridge.
pub fn m8_status(drive: &mut dyn TapeDrive) -> Result<M8Status> {
    if drive.info().generation != Some(Generation::Lto8) {
        return Ok(M8Status::NotEligible("M8 cartridges can only be created by an LTO-8 drive".into()));
    }
    let densities = drive.report_density(true)?;
    let codes: Vec<u8> = densities.iter().map(|d| d.primary).collect();
    if codes == [LTO7_M8] {
        return Ok(M8Status::AlreadyM8);
    }
    if !codes.contains(&LTO7) {
        return Ok(M8Status::NotEligible(format!("cartridge reports densities {codes:02x?}; only LTO-7 cartridges can become M8")));
    }
    if drive.media_info()?.medium_type == medium_type::LTO7_WORM {
        return Ok(M8Status::NotEligible("LTO-7 WORM cartridges cannot become M8".into()));
    }
    if offers_m8(&densities) {
        return Ok(M8Status::Eligible);
    }
    // With the default preference the drive may not offer 5Dh even for an eligible cartridge:
    // ask again with the preference set to M8.
    let previous = match drive.preferred_density(medium_type::LTO7_DATA) {
        Ok(p) => p,
        Err(Error::Unsupported(why)) => {
            return Ok(M8Status::NotEligible(format!("the drive offers only LTO-7 for it, and cannot be asked further ({why})")));
        }
        Err(e) => return Err(e),
    };
    let asked = with_preference(drive, previous, |d| d.report_density(true))?;
    Ok(if offers_m8(&asked) {
        M8Status::Eligible
    } else {
        M8Status::NotEligible("the drive does not count it as new enough to become M8; it offers only LTO-7, even with M8 preferred".into())
    })
}

/// The drive's density list offers M8 (5Dh) as writable.
fn offers_m8(densities: &[DensityDescriptor]) -> bool {
    densities.iter().any(|d| d.primary == LTO7 && d.write_ok) && densities.iter().any(|d| d.primary == LTO7_M8 && d.write_ok)
}

/// Whether the drive prefers M8 for eligible LTO-7 cartridges right now: then the next format,
/// or write from the start, of one makes it an M8. None if the drive has no such setting.
pub fn m8_preferred(drive: &mut dyn TapeDrive) -> Result<Option<bool>> {
    match drive.preferred_density(medium_type::LTO7_DATA) {
        Ok(p) => Ok(Some(p == LTO7_M8)),
        Err(Error::Unsupported(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run `f` with the preferred density for LTO-7 cartridges set to M8, then set it back to
/// `previous` whatever `f` returned, and check that it reads back so: a drive left preferring
/// M8 would make the next eligible cartridge written from the start an M8.
fn with_preference<T>(drive: &mut dyn TapeDrive, previous: u8, f: impl FnOnce(&mut dyn TapeDrive) -> Result<T>) -> Result<T> {
    drive.set_preferred_density(medium_type::LTO7_DATA, LTO7_M8)?;
    let done = f(drive);
    let restored = drive.set_preferred_density(medium_type::LTO7_DATA, previous).and_then(|()| {
        // 00h means the native density, which is 5Ch.
        let native = |p: u8| if p == 0 { LTO7 } else { p };
        match drive.preferred_density(medium_type::LTO7_DATA)? {
            now if native(now) == native(previous) => Ok(()),
            now => Err(Error::Invalid(format!(
                "the drive's preferred density for LTO-7 cartridges reads {now:#04x} after setting it back to {previous:#04x}"
            ))),
        }
    });
    let done = done?;
    restored?;
    Ok(done)
}

/// Convert the loaded cartridge to M8, if the drive counts it as eligible. Formatting erases
/// what is on it, and the conversion cannot be undone. The drive's preferred-density setting is
/// put back afterwards.
pub fn format_m8(drive: &mut dyn TapeDrive) -> Result<()> {
    match m8_status(drive)? {
        M8Status::Eligible => {}
        M8Status::AlreadyM8 => return Ok(()),
        M8Status::NotEligible(why) => return Err(Error::Invalid(why)),
    }
    let previous = drive.preferred_density(medium_type::LTO7_DATA)?;
    with_preference(drive, previous, |d| d.format(PartitionLayout::Single))?;
    match m8_status(drive)? {
        M8Status::AlreadyM8 => Ok(()),
        other => Err(Error::Invalid(format!(
            "cartridge did not become M8 ({other:?}); the library may be overriding the preferred cartridge type"
        ))),
    }
}

//! `ltoarc tape`: register cartridges, move them, inspect and initialize them.

use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use clap::Subcommand;
use ltoarc_catalog::{DriveRow, LibraryRow, VolumeRow};
use ltoarc_device::m8::{self, M8Status};
use ltoarc_engine::tapeio::{inspect, write_label, Content};
use ltoarc_device::{parse_barcode, Access, Changer, Element, ElementType, Error as DevError, Generation, Inventory, Readiness, TapeDrive};
use ltoarc_format::VolumeLabel;
use ltoarc_scsi::density::LTO7;
use ltoarc_scsi::mam::{self, id, Attribute};

use crate::ctx::{opt, Ctx, Purpose, READY_TIMEOUT};
use crate::hold::Hold;
use crate::table::{when, Table};

#[derive(Subcommand)]
pub enum TapeCmd {
    /// Read library inventories and record every barcoded cartridge. With --slot and --name,
    /// record a cartridge whose barcode the library cannot read under a name of your choice.
    Register {
        /// Only this library (name or serial).
        #[arg(long)]
        library: Option<String>,
        /// Where a cartridge without a readable barcode is: a storage slot (1-based) or an I/E
        /// slot (ie1, ie2, ...). Naming one the catalog lost track of records it there again.
        #[arg(long, requires = "name")]
        slot: Option<String>,
        /// Name for that cartridge (used wherever a barcode would be; written to its cartridge memory).
        #[arg(long, requires = "slot")]
        name: Option<String>,
        /// Generation of that cartridge, if known (e.g. LTO-7); otherwise learned on load.
        /// "LTO-7 M8" for a new LTO-7 cartridge to be used as M8: it is formatted as M8 when
        /// first written (in an LTO-8 drive).
        #[arg(long)]
        generation: Option<String>,
    },
    /// Remove a cartridge from the catalog (registered by mistake, gone for good). One that
    /// holds sessions needs --force: the sessions held only on it are forgotten with it (asks
    /// first unless --yes). A barcoded cartridge still in a library is recorded again by the
    /// next `tape register`.
    Unregister {
        barcode: String,
        /// Also when it holds sessions: those held only on it are forgotten with it.
        #[arg(long)]
        force: bool,
        /// Do not ask.
        #[arg(long)]
        yes: bool,
    },
    /// Rename a cartridge named by hand (one whose barcode the library cannot read). Its
    /// sessions, history and place go with it; its ltoarc label and cartridge memory keep the
    /// old name.
    Rename {
        barcode: String,
        /// The new name (up to 32 letters, digits, '-', '_', '.').
        name: String,
    },
    /// Record the generation of cartridges the library reports without a media identifier
    /// (6-character barcodes such as MF2670, or ones named by hand), so tape sets and drive
    /// choice know it before the first load: `tape generation LTO-8 MF2670 MH7973`. Only for
    /// cartridges not written yet; a drive that reports otherwise on load is believed.
    /// "LTO-7 M8": a new LTO-7 cartridge to be formatted as M8 when first written.
    Generation {
        /// LTO-5, LTO-6, LTO-7, "LTO-7 M8", LTO-8, LTO-9, ...
        generation: String,
        #[arg(required = true)]
        barcodes: Vec<String>,
    },
    /// List recorded cartridges.
    List,
    /// Move a cartridge into a drive.
    Load {
        barcode: String,
        /// Drive to use (default: a free one that can read its generation).
        #[arg(long)]
        drive: Option<String>,
    },
    /// Unload a drive and put its cartridge back in a slot.
    Unload {
        /// Drive name; may be omitted when only one drive holds a cartridge.
        #[arg(long)]
        drive: Option<String>,
        /// Destination slot number (default: where it came from, else the first free slot).
        #[arg(long)]
        slot: Option<i64>,
    },
    /// Move cartridges to other slots of their library, or to an I/E slot to take them out:
    /// `tape move DC8001L8 5`, or several at once, `tape move DC8001L8=5 DC8002L8=ie`. A place
    /// is a slot number, `ie` (a free I/E slot) or `ieN`. Cartridges that change places go
    /// through a free slot.
    Move {
        /// BARCODE PLACE, or BARCODE=PLACE ...
        #[arg(required = true, value_name = "MOVES")]
        moves: Vec<String>,
        /// Exchange with the cartridge in a place that is taken: it goes where the other came from.
        #[arg(long)]
        swap: bool,
        /// Only show the moves.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show what is known about a cartridge; reads cartridge memory and label if it is loaded.
    Info {
        /// The cartridge (default: the one in --drive).
        barcode: Option<String>,
        /// Inspect whatever is in this drive.
        #[arg(long)]
        drive: Option<String>,
    },
    /// Ask an LTO-8 drive whether an LTO-7 cartridge is still new enough to become an M8
    /// (9 TB). Nothing is written to it. The answer goes to its events, with its loads and
    /// amount written.
    M8Test {
        barcode: String,
        /// LTO-8 drive to use (default: the one it is in, else a free LTO-8 drive in its library).
        #[arg(long)]
        drive: Option<String>,
        /// Leave a cartridge the test loaded in the drive.
        #[arg(long)]
        keep_loaded: bool,
    },
    /// Write the ltoarc label and cartridge memory attributes (dry run without --yes).
    Init {
        barcode: String,
        /// Pool to record on the cartridge (a name for grouping cartridges, e.g. offsite).
        #[arg(long)]
        pool: Option<String>,
        /// Format an LTO-7 cartridge as Type M (9 TB) first, if the drive counts it as new (see
        /// `tape m8-test`). Irreversible; LTO-8 drives only.
        #[arg(long)]
        m8: bool,
        /// Overwrite a cartridge that already holds data (an ltoarc label or anything else).
        #[arg(long)]
        force: bool,
        /// Drive to use (default: a free one that can write its generation).
        #[arg(long)]
        drive: Option<String>,
        /// Actually do it.
        #[arg(long)]
        yes: bool,
    },
    /// Rebuild catalog entries by reading the cartridge (no catalog needed).
    Scan {
        barcode: String,
        /// Re-read sessions already in the catalog and replace them.
        #[arg(long)]
        replace: bool,
        /// Drive to use (default: a free one that can read its generation).
        #[arg(long)]
        drive: Option<String>,
    },
    /// Close a session left unfinished on a cartridge (crash, power cut): catalog what reached
    /// the tape, append a fresh volume catalog, and mark the cartridge clean.
    Recover {
        barcode: String,
        /// Drive to use (default: a free one that can write its generation).
        #[arg(long)]
        drive: Option<String>,
    },
    /// Make the library re-read all barcodes (moves the robot).
    Rescan {
        /// Only this library (name or serial; default: all).
        #[arg(long)]
        library: Option<String>,
        /// Actually do it (otherwise only says what it would do).
        #[arg(long)]
        yes: bool,
    },
}

pub fn run(ctx: &Ctx, cmd: TapeCmd) -> Result<()> {
    match cmd {
        TapeCmd::Register { library, slot: Some(slot), name: Some(name), generation } => {
            register_unlabelled(ctx, library.as_deref(), &slot, &name, generation.as_deref())
        }
        TapeCmd::Register { library, .. } => register(ctx, library.as_deref()),
        TapeCmd::Unregister { barcode, force, yes } => unregister(ctx, &barcode, force, yes),
        TapeCmd::Rename { barcode, name } => rename(ctx, &barcode, &name),
        TapeCmd::Generation { generation, barcodes } => set_generation(ctx, &generation, &barcodes),
        TapeCmd::List => list(ctx),
        TapeCmd::Load { barcode, drive } => load(ctx, &barcode, drive.as_deref()).map(|_| ()),
        TapeCmd::Unload { drive, slot } => unload(ctx, drive.as_deref(), slot),
        TapeCmd::Move { moves, swap, dry_run } => crate::arrange::run(ctx, &moves, swap, dry_run),
        TapeCmd::Info { barcode, drive } => info(ctx, barcode.as_deref(), drive.as_deref()),
        TapeCmd::M8Test { barcode, drive, keep_loaded } => m8_test(ctx, &barcode, drive.as_deref(), keep_loaded),
        TapeCmd::Init { barcode, pool, m8, force, drive, yes } => {
            init(ctx, &barcode, pool, m8, force, drive.as_deref(), yes)
        }
        TapeCmd::Rescan { library, yes } => rescan(ctx, library.as_deref(), yes),
        TapeCmd::Scan { barcode, replace, drive } => crate::archive::scan(ctx, &barcode, replace, drive.as_deref()),
        TapeCmd::Recover { barcode, drive } => recover(ctx, &barcode, drive.as_deref()),
    }
}

fn register(ctx: &Ctx, only: Option<&str>) -> Result<()> {
    let libs = match only {
        Some(l) => vec![ctx.library(l)?],
        None => ctx.cat.libraries()?,
    };
    if libs.is_empty() {
        bail!("no libraries recorded; run `ltoarc hw scan` first");
    }
    let mut t = Table::new(&["BARCODE", "GEN", "KIND", "STATE", "LOCATION", ""]);
    for lib in &libs {
        // With the robot held: a cartridge another process moves meanwhile would look lost.
        let (_arm, _, inv) = ctx.hold_changer(lib)?;
        let mut present = Vec::new();
        // Places holding a cartridge without a readable barcode, and of those the ones where
        // the catalog records none.
        let mut unlabelled = Vec::new();
        let mut strangers = Vec::new();
        for e in inv.elements.iter().filter(|e| e.full) {
            let Some(bc) = &e.barcode else {
                unlabelled.push(e.address as i64);
                match ctx.cat.unlabelled_at(lib.id, e.address as i64)? {
                    Some(v) => t.row(vec![v.barcode.clone(), opt(&v.generation), v.kind.clone(), v.state.clone(), ctx.location(&v)?, "no label".into()]),
                    None => strangers.push(e),
                }
                continue;
            };
            let place = lib.element_name(e.address as i64);
            let b = parse_barcode(bc);
            let (v, new) =
                ctx.cat.volume_seen(bc, b.generation.map(|g| g.name()), b.kind.as_str(), lib.id, e.address as i64)?;
            if new {
                ctx.cat.log_event("tape", bc, &format!("registered in {} {place}", lib.name))?;
            }
            present.push(bc.clone());
            t.row(vec![
                bc.clone(),
                opt(&v.generation),
                v.kind.clone(),
                v.state.clone(),
                ctx.location(&v)?,
                if new { "new".into() } else { String::new() },
            ]);
            if b.generation.is_none() && b.kind != ltoarc_device::MediaKind::Cleaning && v.generation.is_none() {
                crate::note!(
                    "note: {bc} has no media identifier (e.g. \"L8\"); its generation is learned when it is loaded. \
                     Libraries can usually be set to report 8-character labels."
                );
            }
        }
        let mut unnamed = Vec::new();
        for e in &strangers {
            let place = lib.element_name(e.address as i64);
            if let Some(mut v) = came_from(ctx, lib, e, &strangers, &unlabelled)? {
                // The robot moved it and the catalog was not told (a crash or power cut
                // half-way); the library says where from.
                let was = ctx.location(&v)?;
                v.element = Some(e.address as i64);
                ctx.cat.update_volume(&v)?;
                ctx.cat.log_event("tape", &v.barcode, &format!("found in {} {place}, moved there from {was} unrecorded", lib.name))?;
                crate::note!("note: {} (no barcode) is in {} {place}: it was moved there from {was} without the catalog being told", v.barcode, lib.name);
                t.row(vec![v.barcode.clone(), opt(&v.generation), v.kind.clone(), v.state.clone(), ctx.location(&v)?, "no label, found".into()]);
                continue;
            }
            let exception = e.exception.map(|(a, q)| format!("{a:02X}/{q:02X}"));
            let why = exception.as_ref().map_or(String::new(), |x| format!(" (exception {x})"));
            let hint = match e.kind {
                ElementType::Storage | ElementType::ImportExport => {
                    let arg = place.strip_prefix("slot ").map(str::to_string).or_else(|| place.strip_prefix("I/E ").map(|n| format!("ie{n}")));
                    arg.map_or(String::new(), |a| format!("; name it with `ltoarc tape register --slot {a} --name NAME` (or on the Library page)"))
                }
                _ => "; `ltoarc tape unload` puts it in a slot, where it can be named".into(),
            };
            crate::note!("warning: {} {place}: cartridge without a readable barcode{why}{hint}", lib.name);
            unnamed.push((e.address as i64, exception, e.source.map(i64::from)));
        }
        ctx.cat.set_unnamed(lib.id, &unnamed)?;
        for bc in ctx.cat.volumes_missing_from_with(lib.id, &present, &unlabelled)? {
            crate::note!("note: {bc} is no longer in {}", lib.name);
            ctx.cat.log_event("tape", &bc, &format!("left {}", lib.name))?;
        }
    }
    t.print();
    Ok(())
}

/// The catalog's cartridge without barcode that the one found at `e` (where the catalog
/// records none) is, if the library says: the one recorded at the element `e`'s cartridge was
/// last moved from, when that element holds no cartridge without barcode any more and no
/// other such stranger came from it.
fn came_from(ctx: &Ctx, lib: &LibraryRow, e: &Element, strangers: &[&Element], unlabelled: &[i64]) -> Result<Option<VolumeRow>> {
    let Some(src) = e.source.filter(|s| *s != e.address) else { return Ok(None) };
    if unlabelled.contains(&(src as i64)) || strangers.iter().filter(|o| o.source == Some(src)).count() > 1 {
        return Ok(None);
    }
    Ok(ctx.cat.unlabelled_at(lib.id, src as i64)?)
}

/// A name for a cartridge without barcode: it is used wherever a barcode would be, in tape
/// sets (where ',' and '..' mean lists and ranges) and in cartridge memory (32 characters).
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 32 || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) || name.contains("..") {
        bail!("{name:?}: a cartridge name is 1 to 32 letters, digits, '-', '_' or '.' (no \"..\"), e.g. DC1001L7");
    }
    Ok(())
}

fn unregister(ctx: &Ctx, barcode: &str, force: bool, yes: bool) -> Result<()> {
    let v = ctx.volume(barcode)?;
    let parts = ctx.cat.volume_sessions(v.id)?;
    if !parts.is_empty() {
        if !force {
            let mut sids: Vec<i64> = parts.iter().map(|p| p.session_id).collect();
            sids.sort();
            sids.dedup();
            bail!("{} holds {} session(s); add --force to forget them with it", v.barcode, sids.len());
        }
        crate::archive::confirm_loss(ctx, std::slice::from_ref(&v), &[], yes, "forget")?;
    }
    let gone = ctx.cat.forget_volume(v.id)?;
    ctx.cat.delete_volume(v.id)?;
    ctx.cat.log_event("tape", &v.barcode, &format!("unregistered ({gone} session(s) forgotten)"))?;
    println!("{} removed from the catalog{}", v.barcode, if gone > 0 { format!("; forgot {gone} session(s) held only there") } else { String::new() });
    if v.labelled && v.library_id.is_some() && v.element.is_some() {
        println!("it is still in {}: the next `ltoarc tape register` records it again", ctx.location(&v)?);
    }
    Ok(())
}

fn set_generation(ctx: &Ctx, generation: &str, barcodes: &[String]) -> Result<()> {
    let g = generation.parse::<Generation>().map_err(|e| anyhow!(e))?;
    for bc in barcodes {
        let mut v = ctx.volume(bc)?;
        if v.kind == "cleaning" {
            bail!("{} is a cleaning cartridge", v.barcode);
        }
        if let Some(b) = ltoarc_device::parse_barcode(&v.barcode).generation {
            if b != g && !(b == Generation::Lto7 && g == Generation::M8) {
                bail!("the barcode of {} says {b}", v.barcode);
            }
        }
        let was = v.generation.clone();
        if was.as_deref() == Some(g.name()) {
            println!("{} is already recorded as {g}", v.barcode);
            continue;
        }
        if v.state != "new" || v.uuid.is_some() {
            bail!("{} has been written as {}; its generation came from the drive", v.barcode, opt(&was));
        }
        // Loaded before: the drive told (cartridge statistics are taken on every load).
        if was.is_some() && !ctx.cat.volume_stats(v.id, 1)?.is_empty() && !(g == Generation::M8 && was.as_deref() == Some(Generation::Lto7.name())) {
            bail!("a drive reported {} as {} when it was loaded", v.barcode, opt(&was));
        }
        if g == Generation::M8 && was.as_deref().is_some_and(|w| w != Generation::Lto7.name()) {
            bail!("only an LTO-7 cartridge can become M8; {} is recorded as {}", v.barcode, opt(&was));
        }
        v.generation = Some(g.name().to_string());
        ctx.cat.update_volume(&v)?;
        ctx.cat.log_event("tape", &v.barcode, &format!("generation set to {g} (was {})", was.as_deref().unwrap_or("not known")))?;
        println!("{} recorded as {g}{}", v.barcode, was.map(|w| format!(" (was {w})")).unwrap_or_default());
    }
    Ok(())
}

fn register_unlabelled(ctx: &Ctx, library: Option<&str>, place: &str, name: &str, generation: Option<&str>) -> Result<()> {
    let lib = match library {
        Some(l) => ctx.library(l)?,
        None => match ctx.cat.libraries()?.as_slice() {
            [one] => one.clone(),
            [] => bail!("no libraries recorded; run `ltoarc hw scan` first"),
            _ => bail!("several libraries; choose one with --library"),
        },
    };
    let addr = match place.parse::<crate::arrange::Place>()? {
        crate::arrange::Place::Slot(n) => lib.slot_address(n).ok_or_else(|| anyhow!("{} has no slot {n}", lib.name))?,
        crate::arrange::Place::Ie(Some(n)) => lib.ie_address(n).ok_or_else(|| anyhow!("{} has no I/E slot {n}", lib.name))?,
        crate::arrange::Place::Ie(None) => bail!("say which I/E slot: ie1, ie2, ..."),
    };
    let at = lib.element_name(addr);
    let before = ctx.cat.volume(name)?;
    if before.is_none() {
        check_name(name)?;
    }
    let (_arm, _, inv) = ctx.hold_changer(&lib)?;
    let el = inv.element(addr as u16).ok_or_else(|| anyhow!("{} reports no element for {at}", lib.name))?;
    if !el.full {
        bail!("{} {at} is empty", lib.name);
    }
    if let Some(bc) = &el.barcode {
        bail!("{} {at} holds {bc}, which has a readable barcode; use `ltoarc tape register`", lib.name);
    }
    let generation = generation.map(|g| g.parse::<Generation>().map_err(|e| anyhow!(e))).transpose()?;
    // Not given: what the name's media identifier says (DC2002M8 is an M8), as for a barcode.
    let generation = generation.or_else(|| parse_barcode(name).generation);
    let v = ctx.cat.register_unlabelled(name, generation.map(|g| g.name()), lib.id, addr)?;
    match &before {
        Some(b) => {
            let was = match (b.library_id, b.element) {
                (Some(l), Some(e)) => ctx.cat.library_by_id(l)?.map_or("an unknown library".into(), |l| format!("{} {}", l.name, l.element_name(e))),
                _ => "not in a library".into(),
            };
            ctx.cat.log_event("tape", name, &format!("recorded in {} {at} (was: {was})", lib.name))?;
            println!("{name} recorded in {} {at} (the catalog had it {})", lib.name, if was == "not in a library" { was } else { format!("in {was}") });
            if let (Some(l), Some(e)) = (b.library_id, b.element) {
                if l == lib.id && e != addr && inv.element(e as u16).is_some_and(|x| x.full && x.barcode.is_none()) {
                    println!("note: the cartridge in {} has no name now; name it if it is another one", lib.element_name(e));
                }
            }
        }
        None => {
            ctx.cat.log_event("tape", name, &format!("registered without barcode in {} {at}", lib.name))?;
            println!("{name} registered in {} {at} (no barcode label; tracked by position)", lib.name);
        }
    }
    if v.generation.is_none() {
        println!("its generation is learned the first time it is loaded");
    }
    Ok(())
}

fn rename(ctx: &Ctx, old: &str, new: &str) -> Result<()> {
    let v = ctx.volume(old)?;
    if v.labelled {
        bail!("{old} is the barcode the library reads on it; only cartridges named by hand can be renamed");
    }
    if new == v.barcode {
        bail!("{old} is already called {new}");
    }
    check_name(new)?;
    if ctx.cat.volume(new)?.is_some() {
        bail!("{new} is already the name of another cartridge");
    }
    // Not under a command that uses it now (it knows it by its old name).
    if let (Some(l), Some(e)) = (v.library_id, v.element) {
        if let Some(d) = ctx.cat.drives()?.into_iter().find(|d| d.library_id == Some(l) && d.element == Some(e)) {
            if let Some(who) = ctx.leases.busy(&d)? {
                bail!("{old} is in drive {}, which {who} is using; rename it when that is done", d.name);
            }
        }
    }
    let mut sessions: Vec<i64> = ctx.cat.volume_sessions(v.id)?.iter().map(|p| p.session_id).collect();
    sessions.sort();
    sessions.dedup();
    ctx.cat.rename_volume(v.id, new)?;
    ctx.cat.log_event("tape", new, &format!("renamed from {old}"))?;
    println!("{old} is now {new}");
    // Generation not known yet: take the new name's media identifier, as registering does.
    if v.generation.is_none() {
        if let Some(g) = parse_barcode(new).generation {
            let mut r = ctx.volume(new)?;
            r.generation = Some(g.name().to_string());
            ctx.cat.update_volume(&r)?;
            println!("{new} recorded as {g} (from its name)");
        }
    }
    if v.uuid.is_none() && crate::ctx::wants_m8(&ctx.volume(new)?) {
        println!("note: {new} is formatted as M8 (9 TB) before anything is written to it");
    }
    if v.uuid.is_some() {
        println!("note: its ltoarc label and cartridge memory keep the name {old} (`tape info` shows it); the catalog knows it by its volume UUID");
    }
    if !sessions.is_empty() {
        println!(
            "warning: {new} holds {} session(s), kept with it; tape sets that name it {old} (in jobs, or ranges such as {old}..) no longer include it",
            sessions.len()
        );
    }
    Ok(())
}

/// The cartridges a tape set names, without asking which generation an ambiguous range
/// means (it is then an error).
pub fn resolve_quietly(all: &[VolumeRow], spec: &str) -> Result<Vec<VolumeRow>> {
    resolve_set(all, spec, &mut |_, kinds| bail!("ambiguous: {}", kinds.join(", ")))
}

fn list(ctx: &Ctx) -> Result<()> {
    let mut t = Table::new(&["BARCODE", "GEN", "KIND", "STATE", "POOL", "LOCATION", "UPDATED"]);
    for v in ctx.cat.volumes()? {
        t.row(vec![
            v.barcode.clone(),
            opt(&v.generation),
            v.kind.clone(),
            v.state.clone(),
            v.pool.clone().unwrap_or_else(|| "-".into()),
            ctx.location(&v)?,
            when(v.updated_at),
        ]);
    }
    if t.is_empty() {
        println!("no cartridges recorded; run `ltoarc tape register`");
    } else {
        t.print();
    }
    Ok(())
}

/// Load a cartridge for reading (into a drive that can at least read it), if it is not
/// already in a drive. Returns the drive row and handle.
pub fn load(ctx: &Ctx, barcode: &str, named: Option<&str>) -> Result<(DriveRow, Box<dyn TapeDrive>)> {
    load_for(ctx, barcode, named, Purpose::Read, false).map(|(d, drive, _)| (d, drive))
}

/// Load a cartridge for reading while this process uses the drives it holds for something else.
pub fn load_beside(ctx: &Ctx, barcode: &str, named: Option<&str>) -> Result<(DriveRow, Box<dyn TapeDrive>)> {
    load_for(ctx, barcode, named, Purpose::Read, true).map(|(d, drive, _)| (d, drive))
}

/// Load a cartridge into a drive that can write it.
pub fn load_rw(ctx: &Ctx, barcode: &str, named: Option<&str>) -> Result<(DriveRow, Box<dyn TapeDrive>)> {
    load_for(ctx, barcode, named, Purpose::Write, false).map(|(d, drive, _)| (d, drive))
}

/// Which cartridges a session may write to: those with room; with `--overwrite`, any of its
/// sets, but only as they were when the user agreed to lose what they hold. That may be hours
/// before the session gets to one, and what another process wrote to it since is not the
/// user's to lose.
#[derive(Clone, Debug, Default)]
pub struct Overwrite(Option<std::collections::HashMap<i64, Held>>);

/// A cartridge's volume UUID and the session parts on it: (session, copy, first block).
type Held = (Option<String>, Vec<(i64, i64, i64)>);

fn held(ctx: &Ctx, v: &VolumeRow) -> Result<Held> {
    Ok((v.uuid.clone(), ctx.cat.volume_sessions(v.id)?.iter().map(|sv| (sv.session_id, sv.copy, sv.start_object)).collect()))
}

impl Overwrite {
    /// May overwrite `vols` with what they hold now.
    pub fn agreed(ctx: &Ctx, vols: &[VolumeRow]) -> Result<Overwrite> {
        Ok(Overwrite(Some(vols.iter().map(|v| Ok((v.id, held(ctx, &ctx.volume(&v.barcode)?)?))).collect::<Result<_>>()?)))
    }

    pub fn on(&self) -> bool {
        self.0.is_some()
    }

    /// What keeps a session from writing to cartridge `v` ("filled", "wrote to": what another
    /// process did with it since), if anything does.
    fn refuses(&self, ctx: &Ctx, v: &VolumeRow) -> Result<Option<&'static str>> {
        Ok(match &self.0 {
            _ if !crate::ctx::usable(v, self.on()) => Some("filled"),
            Some(seen) if seen.get(&v.id) != Some(&held(ctx, v)?) => Some("wrote to"),
            _ => None,
        })
    }
}

/// Load cartridge `first` to write to it; when another process filled it while this one waited
/// for the drive (or, with `--overwrite`, wrote to it), the next of `queue` that will do.
/// Returns which one it is, too.
pub fn load_first(
    ctx: &Ctx,
    first: String,
    queue: &mut std::collections::VecDeque<String>,
    named: Option<&str>,
    overwrite: &Overwrite,
) -> Result<(String, DriveRow, Box<dyn TapeDrive>)> {
    let mut bc = first;
    loop {
        let (d, mut drive) = load_rw(ctx, &bc, named)?;
        let Some(did) = overwrite.refuses(ctx, &ctx.volume(&bc)?)? else { return Ok((bc, d, drive)) };
        put_away(ctx, &d, &mut *drive, &bc)?;
        ctx.leases.release(&d);
        let next = loop {
            let n = queue.pop_front().ok_or_else(|| anyhow!("another process {did} {bc} meanwhile, and the tape set has no further cartridge to write to"))?;
            let v = ctx.volume(&n)?;
            if overwrite.refuses(ctx, &v)?.is_none() && v.library_id.is_some_and(|l| ctx.writers(l, &v).is_ok_and(|w| !w.is_empty())) {
                break n;
            }
        };
        crate::note!("another process {did} {bc} meanwhile; continuing with {next}");
        bc = next;
    }
}

/// A drive, open, with the cartridge in it.
type Loaded = (DriveRow, Box<dyn TapeDrive>, VolumeRow);

/// The next cartridge of `queue` that a free drive (other than drive `not`) can write, loaded
/// and ready to be written to. None: there is no such drive or cartridge.
pub fn load_next(
    ctx: &Ctx,
    queue: &mut std::collections::VecDeque<String>,
    not: Option<i64>,
    pool: Option<String>,
    overwrite: &Overwrite,
) -> Result<Option<Loaded>> {
    while let Some((bc, d)) = next_writer(ctx, queue, not)? {
        let (d, mut drive) = load_rw(ctx, &bc, Some(&d.name))?;
        if let Some(did) = overwrite.refuses(ctx, &ctx.volume(&bc)?)? {
            crate::note!("another process {did} {bc} meanwhile; it is left alone");
            put_away(ctx, &d, &mut *drive, &bc)?;
            ctx.leases.release(&d);
            continue;
        }
        let v = ready_for_append(ctx, &d, &mut *drive, &bc, pool, overwrite)?;
        return Ok(Some((d, drive, v)));
    }
    Ok(None)
}

/// Where cartridge `barcode` is: its library, that library's inventory and its element there.
/// One that is in no library is asked for (operator request) when `--wait-tapes` allows,
/// and looked for in every library until it turns up.
type Located = (VolumeRow, LibraryRow, Inventory, Element);

pub fn locate(ctx: &Ctx, barcode: &str) -> Result<Located> {
    let started = std::time::Instant::now();
    let mut asked = false;
    loop {
        if let Some(lib) = ctx.volume(barcode)?.library_id.map(|id| ctx.cat.library_by_id(id)).transpose()?.flatten() {
            // The robot is held only to look: another process may move the cartridge after.
            let (_arm, _, inv) = ctx.hold_changer(&lib)?;
            let v = ctx.volume(barcode)?;
            if let Some(el) = find_in(ctx, &v, &lib, &inv) {
                return Ok((v, lib, inv, el));
            }
        }
        // Inserted somewhere else (or put back after being offsite)?
        for lib in ctx.cat.libraries()? {
            let Ok(mut changer) = ctx.open_changer(&lib) else { continue };
            let _arm = ctx.leases.changer(&lib)?;
            let inv = ctx.inventory(&lib, &mut *changer)?;
            if let Some(el) = inv.elements.iter().find(|e| e.full && e.barcode.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(barcode))).cloned() {
                let mut v = ctx.volume(barcode)?;
                v.library_id = Some(lib.id);
                v.element = Some(el.address as i64);
                ctx.cat.update_volume(&v)?;
                if asked {
                    crate::note!("{barcode} found in {} {}", lib.name, lib.element_name(el.address as i64));
                }
                return Ok((v, lib, inv, el));
            }
        }
        let Some(limit) = ctx.wait_tapes else {
            bail!("{barcode} is not in any library; insert it and run `ltoarc tape register` (or pass --wait-tapes DURATION to wait for it)");
        };
        if started.elapsed() > limit {
            bail!("{barcode} was not inserted within {}s", limit.as_secs());
        }
        if !asked {
            crate::note!("OPERATOR: please insert {barcode} into a library (a free slot or the I/E slot); waiting up to {}s", limit.as_secs());
            ctx.cat.log_event("request", barcode, "insert cartridge")?;
            asked = true;
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

/// Where cartridge `v` is in library `lib`; one without barcode, only when the catalog has it
/// in that library.
fn find_in(ctx: &Ctx, v: &VolumeRow, lib: &LibraryRow, inv: &Inventory) -> Option<Element> {
    if !v.labelled && v.library_id != Some(lib.id) {
        return None;
    }
    ctx.find_element(v, inv)
}

/// The cartridge in element `e` as the catalog knows it: by its barcode or, without one, by
/// the place it was last put in. None: the catalog does not know it.
fn holder_of(ctx: &Ctx, lib: &LibraryRow, e: &Element) -> Result<Option<VolumeRow>> {
    Ok(match &e.barcode {
        Some(b) => ctx.cat.volume(b)?,
        None => ctx.cat.unlabelled_at(lib.id, e.address as i64)?,
    })
}

/// Drive `d` holds a cartridge the catalog does not know (`e` is its bay): nobody could tell
/// where it went, so only `tape unload` takes it out.
fn stranger(d: &DriveRow, e: &Element) -> anyhow::Error {
    let what = e.barcode.as_ref().map_or("a cartridge".to_string(), |b| format!("{b},"));
    anyhow!("drive {} holds {what} which this catalog does not know; take it out first (`ltoarc tape unload --drive {}`)", d.name, d.name)
}

/// The drive in bay `bay` of `lib`, which holds cartridge `barcode`.
fn drive_in_bay(ctx: &Ctx, lib: &LibraryRow, inv: &Inventory, bay: u16, barcode: &str) -> Result<DriveRow> {
    ctx.cat
        .drives()?
        .into_iter()
        .find(|d| d.library_id == Some(lib.id) && crate::ctx::bay(d, inv) == Some(bay))
        .ok_or_else(|| anyhow!("{barcode} is in a drive bay this catalog does not know; run `ltoarc hw scan`"))
}

/// Load a cartridge for `what`. Returns the drive, its lease taken, and whether the cartridge
/// had to be moved there.
///
/// Getting the lease of a drive can take hours, while other processes move cartridges, this
/// one among them perhaps. So what the library shows before only says which drive to wait for;
/// it is read again with the lease taken, and if the cartridge turns out to be somewhere this
/// drive is no use for, the lease is given back and the choice made afresh.
fn load_for(ctx: &Ctx, barcode: &str, named: Option<&str>, what: Purpose, beside: bool) -> Result<(DriveRow, Box<dyn TapeDrive>, bool)> {
    let named = named.map(|n| ctx.drive(n)).transpose()?.map(|d| d.name);
    // Leases held already (other drives of this session) are not this function's to give back.
    let mine: Vec<i64> = ctx.cat.drives()?.iter().filter(|d| ctx.leases.holds(d)).map(|d| d.id).collect();
    loop {
        let (v, lib, inv, el) = locate(ctx, barcode)?;
        let d = if el.kind == ElementType::DataTransfer {
            // In a drive: that one, once nobody uses it.
            let d = drive_in_bay(ctx, &lib, &inv, el.address, barcode)?;
            ctx.lease(&d)?;
            d
        } else {
            ctx.choose_drive(&lib, &inv, &v, named.as_deref(), what, beside)?
        };
        let r = load_into(ctx, &lib, &d, barcode, named.as_deref(), what);
        if let Ok(Some((drive, moved))) = r {
            return Ok((d, drive, moved));
        }
        if !mine.contains(&d.id) {
            ctx.leases.release(&d);
        }
        r?;
    }
}

/// Load `barcode` into drive `d`, whose lease is held (see [`load_for`]). None: the cartridge
/// is somewhere else than expected, and another drive has to be chosen.
fn load_into(ctx: &Ctx, lib: &LibraryRow, d: &DriveRow, barcode: &str, named: Option<&str>, what: Purpose) -> Result<Option<(Box<dyn TapeDrive>, bool)>> {
    let (arm, mut changer, inv) = ctx.hold_changer(lib)?;
    let v = ctx.volume(barcode)?;
    let Some(el) = find_in(ctx, &v, lib, &inv) else { return Ok(None) };
    let bay = bay_in(d, lib, &inv)?;
    let other = named.is_some_and(|n| n != d.name);
    if el.address == bay {
        drop(arm);
        if other {
            bail!("{barcode} is already in drive {}", d.name);
        }
        if what == Purpose::Write && crate::ctx::access(d, &v) != Access::ReadWrite {
            bail!("{barcode} is in drive {}, which cannot write {} media", d.name, opt(&v.generation));
        }
        if what == Purpose::AskM8 && crate::ctx::can(d, &v, what) == Access::None {
            bail!("{barcode} is in drive {}, and only LTO-8 drives can make M8 cartridges; unload it first", d.name);
        }
        let mut drive = ctx.open_drive(d)?;
        if drive.readiness()? != Readiness::Ready {
            drive.load()?;
            drive.wait_ready(READY_TIMEOUT)?;
        }
        crate::note!("{barcode} is in drive {}", d.name);
        return Ok(Some((drive, false)));
    }
    if el.kind == ElementType::DataTransfer || other || crate::ctx::can(d, &v, what) == Access::None {
        return Ok(None);
    }
    if let Some(held) = inv.element(bay).filter(|e| e.full) {
        // The drive holds another cartridge: put it back and load this one.
        let holder = holder_of(ctx, lib, held)?.ok_or_else(|| stranger(d, held))?;
        // (Unloading takes a while; others may use the robot meanwhile.)
        drop(arm);
        let mut drive = ctx.open_drive(d)?;
        match exchange(ctx, d, &mut *drive, &holder.barcode, barcode) {
            Err(e) if e.is::<Taken>() => return Ok(None),
            r => r?,
        }
        crate::note!("{barcode} loaded in drive {}", d.name);
        return Ok(Some((drive, true)));
    }
    crate::note!("moving {barcode} from {} {} to drive {} ...", lib.name, lib.element_name(el.address as i64), d.name);
    // In the drive bay after this, whatever the drive makes of it.
    robot_move(ctx, lib, &mut *changer, Some(barcode), el.address, bay, &format!("loaded into {}", d.name))?;
    drop(arm);
    let mut drive = ctx.open_drive(d)?;
    settle(ctx, d, &mut *drive, barcode)?;
    crate::note!("{barcode} loaded in drive {}", d.name);
    Ok(Some((drive, true)))
}

/// After the robot put cartridge `barcode` in drive `d`: wait until the drive has it ready, and
/// record what the drive says about it.
fn settle(ctx: &Ctx, d: &DriveRow, drive: &mut dyn TapeDrive, barcode: &str) -> Result<()> {
    match drive.wait_ready(READY_TIMEOUT) {
        Ok(()) => {}
        Err(DevError::NotReady(_)) => {
            drive.load()?;
            drive.wait_ready(READY_TIMEOUT)?;
        }
        Err(e) => return Err(e.into()),
    }
    let mut v = ctx.volume(barcode)?;
    learn_generation(drive, &mut v);
    ctx.cat.update_volume(&v)?;
    ctx.snapshot(d, drive, Some(barcode), "load");
    Ok(())
}

/// Have the robot of `lib`, which is held, move cartridge `name` (None: one the catalog does
/// not know) from one element to another, and record that (`why` goes in the event log). When
/// the move fails, the library is asked where the cartridge is now, and that is recorded.
pub fn robot_move(ctx: &Ctx, lib: &LibraryRow, changer: &mut dyn Changer, name: Option<&str>, from: u16, to: u16, why: &str) -> Result<()> {
    // A stop waits until the cartridge is in place and recorded.
    let _hold = Hold::new();
    let place = |e: u16| lib.element_name(e as i64);
    if let Err(e) = changer.move_medium(from, to) {
        if let Some(name) = name {
            match find_after_failed_move(ctx, lib, changer, name, from, to) {
                Ok(Some(at)) if at == from => {}
                Ok(Some(at)) => crate::note!("note: {name} is in {} {} after the failed move", lib.name, place(at)),
                Ok(None) => crate::note!("warning: the library does not say where {name} is after the failed move; look, and run `ltoarc tape register`"),
                Err(e2) => crate::note!("warning: could not find out where {name} is after the failed move ({e2:#}); run `ltoarc tape register`"),
            }
        }
        return Err(anyhow::Error::from(e).context(format!("moving {} from {} {} to {}", name.unwrap_or("a cartridge"), lib.name, place(from), place(to))));
    }
    match name {
        Some(name) => moved(ctx, name, lib, to as i64, why)
            .with_context(|| format!("{name} was moved to {} {}, but the catalog could not be told; run `ltoarc tape register`", lib.name, place(to))),
        None => Ok(ctx.cat.unnamed_moved(lib.id, from as i64, to as i64)?),
    }
}

/// Where cartridge `name` is after the robot failed to move it, recorded when that is not where
/// the catalog has it. One without barcode is where it was if that is still full; else it is
/// the one cartridge the catalog does not know that is where it was to go, or that the library
/// says came from where it was.
fn find_after_failed_move(ctx: &Ctx, lib: &LibraryRow, changer: &mut dyn Changer, name: &str, from: u16, to: u16) -> Result<Option<u16>> {
    let inv = ctx.inventory(lib, changer)?;
    let v = ctx.volume(name)?;
    let bare = |e: &&Element| e.full && e.barcode.is_none() && e.kind != ElementType::Transport;
    let at = if v.labelled {
        inv.find_barcode(name).filter(|e| e.kind != ElementType::Transport)
    } else if let Some(e) = inv.element(from).filter(bare) {
        Some(e)
    } else {
        let mut new = Vec::new();
        for e in inv.elements.iter().filter(bare).filter(|e| e.address == to || e.source == Some(from)) {
            if ctx.cat.unlabelled_at(lib.id, e.address as i64)?.is_none() {
                new.push(e);
            }
        }
        if new.len() == 1 { new.pop() } else { None }
    };
    let Some(at) = at.map(|e| e.address) else { return Ok(None) };
    if v.library_id != Some(lib.id) || v.element != Some(at as i64) {
        moved(ctx, name, lib, at as i64, &format!("found in {} {} after a failed move", lib.name, lib.element_name(at as i64)))?;
    }
    Ok(Some(at))
}

/// Record that cartridge `barcode` is at `element` of `lib` now (and why, in the event log).
fn moved(ctx: &Ctx, barcode: &str, lib: &LibraryRow, element: i64, why: &str) -> Result<()> {
    let mut v = ctx.volume(barcode)?;
    v.library_id = Some(lib.id);
    v.element = Some(element);
    ctx.cat.update_volume(&v)?;
    ctx.cat.log_event("tape", barcode, why)?;
    Ok(())
}

/// Fill in the generation from what the drive reports, when the barcode did not say.
fn learn_generation(drive: &mut dyn TapeDrive, v: &mut VolumeRow) {
    if let Ok(mi) = drive.media_info() {
        if let Some(g) = mi.generation {
            // A new LTO-7 cartridge meant to be M8 reads as LTO-7 until it is formatted: keep
            // it recorded as M8, or the blank-cartridge path would write it as a plain LTO-7.
            if g == Generation::Lto7 && crate::ctx::wants_m8(v) {
                v.generation = Some(Generation::M8.name().to_string());
                return;
            }
            let was = v.generation.as_deref().and_then(|w| w.parse::<Generation>().ok());
            if was.is_some_and(|w| w != g) {
                crate::note!("note: the drive reports {} as {g}; the catalog had {}", v.barcode, opt(&v.generation));
            }
            v.generation = Some(g.name().to_string());
            return;
        }
    }
    if v.generation.is_none() {
        let code = drive.read_attribute(0, id::MEDIUM_DENSITY_CODE).ok().flatten().and_then(|a| a.as_u64());
        if let Some(g) = code.and_then(|c| Generation::from_density(c as u8)) {
            v.generation = Some(g.name().to_string());
        }
    }
}

fn unload(ctx: &Ctx, named: Option<&str>, slot: Option<i64>) -> Result<()> {
    let drives: Vec<DriveRow> = match named {
        Some(n) => vec![ctx.drive(n)?],
        None => ctx.attached_drives()?,
    };
    let mut targets = Vec::new();
    for d in drives {
        let Some(lib) = d.library_id.and_then(|id| ctx.cat.library_by_id(id).ok().flatten()) else { continue };
        let inv = ctx.read_inventory(&lib)?;
        if crate::ctx::bay(&d, &inv).and_then(|e| inv.element(e)).is_some_and(|e| e.full) {
            targets.push((d, lib));
        }
    }
    let (d, lib) = match targets.len() {
        0 => bail!("no drive holds a cartridge"),
        1 => targets.remove(0),
        _ => bail!("several drives hold cartridges; choose one with --drive"),
    };
    let mut drive = ctx.open_drive(&d)?;
    // What it holds now: a process that was using it may have put its cartridge back.
    let inv = ctx.read_inventory(&lib)?;
    let Some(held) = inv.element(bay_in(&d, &lib, &inv)?).filter(|e| e.full) else {
        bail!("drive {} holds no cartridge any more: the process that used it put it back", d.name);
    };
    let to = slot.map(|n| lib.slot_address(n).ok_or_else(|| anyhow!("{} has no slot {n}", lib.name))).transpose()?.map(|a| a as u16);
    if let Some(to) = to.filter(|a| inv.element(*a).is_some_and(|e| e.full)) {
        bail!("{} {} is not empty", lib.name, lib.element_name(to as i64));
    }
    let barcode = holder_of(ctx, &lib, held)?.map(|v| v.barcode);
    println!("unloading drive {} ...", d.name);
    eject(ctx, &d, &mut *drive, barcode.as_deref())?;
    let (_arm, mut changer, inv) = ctx.hold_changer(&lib)?;
    let (name, dst) = clear_bay(ctx, &d, &lib, &mut *changer, &inv, None, to)?.ok_or_else(|| anyhow!("the cartridge is not in drive {} any more", d.name))?;
    println!("{name} returned to {} {}", lib.name, lib.element_name(dst));
    Ok(())
}

/// Display form of a cartridge memory attribute.
fn mam_value(a: &Attribute) -> String {
    let hex = || a.value.iter().map(|b| format!("{b:02x}")).collect::<String>();
    match (a.id, a.format) {
        (id::FORMAT_DENSITY_CODE | id::MEDIUM_DENSITY_CODE, _) => a.as_u64().map_or_else(hex, |c| {
            let name = Generation::from_density(c as u8).map_or("", |g| g.name());
            format!("{c:02X}h {name}").trim_end().to_string()
        }),
        (id::TEXT_LOCALIZATION_ID | id::MEDIUM_TYPE, _) => a.as_u64().map_or_else(hex, |c| format!("{c:02X}h")),
        (_, mam::Format::Binary) if a.value.len() <= 8 => a.as_u64().map(|n| n.to_string()).unwrap_or_default(),
        (_, mam::Format::Binary) if a.value.iter().all(|b| (0x20..0x7f).contains(b)) => a.as_string(),
        (_, mam::Format::Binary) => hex(),
        _ => a.as_string(),
    }
}


fn info(ctx: &Ctx, barcode: Option<&str>, named: Option<&str>) -> Result<()> {
    if let Some(bc) = barcode {
        let v = ctx.volume(bc)?;
        println!("barcode      {}", v.barcode);
        println!("generation   {}", opt(&v.generation));
        println!("kind         {}", v.kind);
        println!("state        {}", v.state);
        println!("pool         {}", v.pool.as_deref().unwrap_or("-"));
        println!("uuid         {}", v.uuid.as_deref().unwrap_or("-"));
        println!("location     {}", ctx.location(&v)?);
        println!("registered   {}", when(v.registered_at));
        if v.generation.as_deref() == Some("LTO-7 M8") {
            println!("note         M8 cartridges can only be read by LTO-8 drives (not LTO-7 or LTO-9)");
        }
    }
    let target = match (named, barcode) {
        (Some(n), _) => Some(ctx.drive(n)?),
        (None, Some(bc)) => lease_holding(ctx, bc)?,
        (None, None) => bail!("give a barcode or --drive"),
    };
    let Some(d) = target else { return Ok(()) };
    let mut drive = ctx.open_drive(&d)?;
    println!("\ndrive        {} ({} {}, serial {})", d.name, d.vendor, d.product, d.serial);
    match drive.readiness()? {
        Readiness::Ready => {}
        other => {
            println!("drive state  {other:?}");
            return Ok(());
        }
    }
    let mi = drive.media_info()?;
    println!(
        "media        density {:#04x} ({}), medium type {:#04x}{}",
        mi.density,
        mi.generation.map_or("blank/unknown", |g| g.name()),
        mi.medium_type,
        if mi.write_protected { ", WRITE PROTECTED" } else { "" }
    );
    for dd in drive.report_density(true)? {
        println!(
            "density      {:#04x} {:<8} {:>6} GB{}{}",
            dd.primary,
            dd.name,
            dd.capacity_mb / 1000,
            if dd.write_ok { " writable" } else { " read-only" },
            if dd.default { " (default)" } else { "" }
        );
    }
    if d.generation.as_deref() == Some("LTO-8") && drive.report_density(true)?.iter().any(|x| x.primary == LTO7) {
        match m8::m8_status(&mut *drive)? {
            M8Status::Eligible => println!("M8           eligible (new LTO-7 cartridge): `ltoarc tape init --m8` can make it 9 TB"),
            M8Status::AlreadyM8 => println!("M8           yes"),
            M8Status::NotEligible(why) => println!("M8           not eligible: {why}"),
        }
    }
    println!("\ncartridge memory:");
    let mut t = Table::new(&["ID", "ATTRIBUTE", "VALUE"]);
    for a in drive.read_attributes(0)? {
        let value = mam_value(&a);
        if value.is_empty() {
            continue;
        }
        t.row(vec![format!("{:04X}h", a.id), mam::attr_name(a.id).unwrap_or("").into(), value]);
    }
    t.print();
    println!();
    match inspect(&mut *drive)? {
        Content::Blank => println!("content      blank"),
        Content::Foreign(why) => println!("content      not ltoarc ({why})"),
        Content::Ltoarc(l) => {
            println!("content      ltoarc volume {} (format {}), label barcode {}", l.volume_uuid, l.format_version, l.barcode);
            println!("             pool {}, created {} by {}", l.pool.as_deref().unwrap_or("-"), l.created, l.created_by);
        }
    }
    Ok(())
}

/// The drive cartridge `barcode` is in, with its lease taken; None when it is in none, or was
/// put back while this waited for the drive.
fn lease_holding(ctx: &Ctx, barcode: &str) -> Result<Option<DriveRow>> {
    while let Some((d, _)) = ctx.drive_holding(barcode)? {
        ctx.lease(&d)?;
        if ctx.drive_holding(barcode)?.is_some_and(|(now, _)| now.id == d.id) {
            return Ok(Some(d));
        }
        ctx.leases.release(&d);
    }
    Ok(None)
}

/// `tape m8-test`: ask an LTO-8 drive whether the cartridge can still become an M8 (see
/// [`m8::m8_status`]). Nothing is written to it; the answer goes to its events with its usage,
/// so what counts as "new enough" can be learned over time. A cartridge the test loads goes
/// back to its slot afterwards (unless `keep_loaded`); one already in a drive stays there.
fn m8_test(ctx: &Ctx, barcode: &str, named: Option<&str>, keep_loaded: bool) -> Result<()> {
    let v = ctx.volume(barcode)?;
    if v.kind == "cleaning" {
        bail!("{barcode} is a cleaning cartridge");
    }
    let (d, mut drive, moved) = load_for(ctx, barcode, named, Purpose::AskM8, false)?;
    m8_ask(ctx, barcode, &d, &mut *drive)?;
    drop(drive);
    if moved && !keep_loaded {
        put_back_all(ctx);
    }
    Ok(())
}

fn m8_ask(ctx: &Ctx, barcode: &str, d: &DriveRow, drive: &mut dyn TapeDrive) -> Result<()> {
    let attrs = drive.read_attributes(0).unwrap_or_default();
    let n = |i: u16| attrs.iter().find(|a| a.id == i).and_then(|a| a.as_u64());
    let count = |i: u16, what: &str| match n(i) {
        Some(1) => format!("1 {what}"),
        Some(x) => format!("{x} {what}s"),
        None => format!("? {what}s"),
    };
    let usage = format!(
        "{}, {}, {} written",
        count(id::LOAD_COUNT, "load"),
        count(id::INITIALIZATION_COUNT, "initialization"),
        n(id::TOTAL_MB_WRITTEN).map_or("?".into(), |mib| crate::archive::human(mib << 20)),
    );
    let mi = drive.media_info()?;
    println!("drive        {} ({} {})", d.name, d.vendor, d.product.trim());
    println!("media        density {:#04x} ({})", mi.density, mi.generation.map_or("blank/unknown", |g| g.name()));
    println!("usage        {usage}");
    if let Some(made) = attrs.iter().find(|a| a.id == id::MEDIUM_MANUFACTURE_DATE).map(|a| a.as_string()) {
        let made = made.trim();
        if made.len() == 8 && made.bytes().all(|b| b.is_ascii_digit()) {
            println!("made         {}-{}-{}", &made[..4], &made[4..6], &made[6..]);
        } else if !made.is_empty() {
            println!("made         {made}");
        }
    }
    if m8::m8_preferred(drive)? == Some(true) {
        // Set by a library, a tool, or by hand; it lasts until the cartridge is unloaded.
        println!("warning      the drive already prefers M8 for LTO-7 cartridges (left so): formatting or writing");
        println!("             an eligible one from the start makes it an M8 for good");
    }
    let status = m8::m8_status(drive)?;
    let verdict = match &status {
        M8Status::Eligible => "eligible".to_string(),
        M8Status::AlreadyM8 => "already M8".to_string(),
        M8Status::NotEligible(why) => format!("not eligible: {why}"),
    };
    match &status {
        M8Status::Eligible => {
            println!("M8           eligible: the drive counts it as new enough to become an M8 (9 TB)");
            println!("             `ltoarc tape init {barcode} --m8 --yes` converts it (with --force if it holds data);");
            println!("             this cannot be undone, and afterwards only LTO-8 drives can use it (not LTO-7 or LTO-9)");
        }
        _ => println!("M8           {verdict}"),
    }
    println!("nothing was written to {barcode}");
    ctx.cat.log_event("tape", barcode, &format!("M8 test in {} ({usage}): {verdict}", d.name))?;
    Ok(())
}

fn init(
    ctx: &Ctx,
    barcode: &str,
    pool: Option<String>,
    want_m8: bool,
    force: bool,
    named: Option<&str>,
    yes: bool,
) -> Result<()> {
    let v = ctx.volume(barcode)?;
    if v.kind == "cleaning" {
        bail!("{barcode} is a cleaning cartridge");
    }
    let holding = ctx.drive_holding(barcode)?;
    if holding.is_none() && !yes {
        let m8_if_blank = !want_m8 && v.uuid.is_none() && recorded_m8(&v);
        println!(
            "dry run: {barcode} would be loaded, inspected, and labelled{}.",
            if want_m8 { " after M8 formatting" } else if m8_if_blank { " (after M8 formatting if it is blank: it is recorded as LTO-7 M8)" } else { "" }
        );
        println!("re-run with --yes to do it.");
        return Ok(());
    }
    let sessions = |id: i64| -> Result<Vec<i64>> { Ok(ctx.cat.volume_sessions(id)?.iter().map(|p| p.session_id).collect()) };
    let before = sessions(v.id)?;
    let (d, mut drive) = load_rw(ctx, barcode, named)?;
    // The cartridge may have been in use for hours meanwhile.
    let v = ctx.volume(barcode)?;
    if sessions(v.id)?.iter().any(|s| !before.contains(s)) {
        bail!("another process wrote to {barcode} while this one waited for the drive; nothing was done to it");
    }
    let mut actions = Vec::new();
    let mut want_m8 = want_m8;
    match inspect(&mut *drive)? {
        // Recorded as M8: it becomes one, as in a backup (written as a plain LTO-7 it never could).
        Content::Blank if recorded_m8(&v) => want_m8 = true,
        Content::Blank => {}
        Content::Ltoarc(l) if force => {
            let n = ctx.cat.volume_sessions(v.id)?.len();
            actions.push(format!(
                "DESTROY existing ltoarc volume {} (pool {}), and forget the {n} session part(s) the catalog has on it",
                l.volume_uuid,
                l.pool.unwrap_or_default()
            ));
        }
        Content::Ltoarc(l) => bail!(
            "{barcode} already holds ltoarc volume {} (pool {}); use --force to erase it",
            l.volume_uuid,
            l.pool.unwrap_or_default()
        ),
        Content::Foreign(why) if force => actions.push(format!("DESTROY existing non-ltoarc data ({why})")),
        Content::Foreign(why) => bail!("{barcode} holds data that is not ltoarc ({why}); use --force to overwrite it"),
    }
    let mut m8_needed = false;
    if want_m8 {
        match m8::m8_status(&mut *drive)? {
            M8Status::Eligible => {
                m8_needed = true;
                actions.push("format as M8 (LTO-7 Type M, 9 TB). IRREVERSIBLE; afterwards only LTO-8 drives can use it".into());
            }
            M8Status::AlreadyM8 => println!("{barcode} is already M8"),
            M8Status::NotEligible(why) => bail!("cannot make {barcode} an M8: {why}{}", if recorded_m8(&v) { " (it is recorded as LTO-7 M8)" } else { "" }),
        }
    }
    actions.push(format!("write ltoarc label (pool {}) and cartridge memory attributes", pool.as_deref().unwrap_or("-")));
    println!("{barcode} in drive {}:", d.name);
    for a in &actions {
        println!("  - {a}");
    }
    if !yes {
        println!("dry run; re-run with --yes to do it.");
        return Ok(());
    }
    if m8_needed {
        println!("formatting {barcode} as M8 ...");
        m8::format_m8(&mut *drive).context("M8 format")?;
        ctx.cat.log_event("tape", barcode, "formatted as M8")?;
    }
    let forgotten = ctx.cat.forget_volume(v.id)?;
    if forgotten > 0 {
        println!("removed {forgotten} session(s) held only on {barcode} from the catalog");
    }
    let (_, generation) = label_cartridge(ctx, &d, &mut *drive, barcode, pool)?;
    if generation == Generation::M8 && v.labelled && !barcode.to_ascii_uppercase().ends_with("M8") {
        println!("relabel the cartridge with an \"M8\" media identifier so the library reports it correctly");
    }
    Ok(())
}

/// Write the ltoarc label to the cartridge loaded in `drive` and record it in the catalog.
fn label_cartridge(
    ctx: &Ctx,
    d: &DriveRow,
    drive: &mut dyn TapeDrive,
    barcode: &str,
    pool: Option<String>,
) -> Result<(VolumeRow, Generation)> {
    // Formatted density, else what loading learned from cartridge memory, else the drive's
    // default density for this cartridge.
    let mi = drive.media_info()?;
    let learned = ctx.volume(barcode)?.generation.and_then(|g| g.parse::<Generation>().ok());
    let default = drive.report_density(true)?.into_iter().find(|d| d.default).and_then(|d| Generation::from_density(d.primary));
    let generation = mi
        .generation
        .or(learned)
        .or(default)
        .ok_or_else(|| anyhow!("cannot tell the media generation of {barcode}"))?;
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut label = VolumeLabel::new(barcode, generation.name(), pool.clone(), created);
    let max_block = drive.max_block_size()? as u32;
    if max_block < label.block_size {
        // Largest power of two the host can transfer; at least 64 KiB.
        label.block_size = (1u32 << (31 - max_block.leading_zeros())).max(64 << 10);
        crate::note!("note: this host transfers at most {max_block} bytes per command; using {} byte blocks", label.block_size);
    }
    for w in write_label(drive, &label)? {
        crate::note!("warning: {w}");
    }
    // The cartridge's own figure (MAM 0001h, maximum capacity in partition, MiB), else the
    // drive's nominal one for the density.
    let capacity = match drive.read_attribute(0, 0x0001).ok().flatten().and_then(|a| a.as_u64()) {
        Some(mib) => Some((mib * 1_048_576 / 1_000_000) as i64),
        None => drive.report_density(true)?.into_iter().find(|x| x.default).map(|x| x.capacity_mb as i64),
    };
    let mut v = ctx.volume(barcode)?;
    v.generation = Some(generation.name().to_string());
    v.state = "scratch".into();
    v.uuid = Some(label.volume_uuid.to_string());
    v.pool = pool;
    v.capacity_mb = capacity;
    v.block_size = Some(label.block_size as i64);
    ctx.cat.update_volume(&v)?;
    ctx.cat.log_event("tape", barcode, &format!("initialized as {} volume {}", generation, label.volume_uuid))?;
    ctx.snapshot(d, drive, Some(barcode), "init");
    println!("{barcode} initialized: {} volume {}", generation, label.volume_uuid);
    Ok((v, generation))
}

/// Cartridges named on the command line, in order: barcodes, comma-separated, each possibly
/// a range such as DC8001L8..DC8020L8. A name without a media identifier (DC8001, or a range
/// DC8001..DC8020) matches the registered cartridge of any generation, so a set may mix
/// generations and libraries; numbers of a range that are not registered are skipped. Where
/// a number is registered in more than one generation, a range that starts with a media
/// identifier (DC8001L8..DC8020) takes that one; otherwise the user is asked which, or, when
/// not at a terminal, the command stops.
pub fn tape_set(ctx: &Ctx, spec: &str) -> Result<Vec<VolumeRow>> {
    let all = ctx.cat.volumes()?;
    resolve_set(&all, spec, &mut |names, kinds| {
        use std::io::{BufRead, IsTerminal, Write};
        let listed = names.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
        let more = if names.len() > 8 { format!(" and {} more", names.len() - 8) } else { String::new() };
        if !std::io::stdin().is_terminal() {
            bail!(
                "{listed}{more} match cartridges of more than one generation ({}); start the range with the media type to use, e.g. {}{}..",
                kinds.join(", "),
                names[0],
                kinds[0]
            );
        }
        loop {
            print!("{listed}{more} match cartridges of more than one generation. Which media type? [{}] ", kinds.join("/"));
            std::io::stdout().flush()?;
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line)? == 0 {
                bail!("no media type chosen");
            }
            let pick = line.trim().to_ascii_uppercase();
            if kinds.contains(&pick) {
                return Ok(pick);
            }
        }
    })
}

/// Picks the media type for ambiguous numbers: (numbers, media types they come in).
type ChooseType<'a> = dyn FnMut(&[String], &[String]) -> Result<String> + 'a;

/// A label's media identifier (L8, M8, LY, ...), if it ends with one.
fn media_suffix(name: &str) -> Option<String> {
    ltoarc_device::parse_barcode(name).generation.map(|_| name.trim()[name.trim().len() - 2..].to_ascii_uppercase())
}

/// The cartridges `spec` names among `all` (see [`tape_set`]). `choose` picks the media type
/// for numbers registered in several generations when the spec does not say which.
fn resolve_set(all: &[VolumeRow], spec: &str, choose: &mut ChooseType) -> Result<Vec<VolumeRow>> {
    enum Slot<'a> {
        One(&'a VolumeRow),
        Several(String, Vec<&'a VolumeRow>),
    }
    let mut slots: Vec<Slot> = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // (names to look up, media type they must have, media type preferred)
        let (names, exact, prefer) = match part.split_once("..") {
            Some((a, b)) => {
                let a = a.trim();
                // "DC5001..": DC5001, DC5002, ... up to the first number not registered.
                let open;
                let b = match b.trim() {
                    "" => {
                        open = open_end(all, a)?;
                        open.as_str()
                    }
                    b => b,
                };
                match (media_suffix(a), media_suffix(b)) {
                    (Some(x), Some(y)) if x == y => (expand(a, b)?, Some(x), None),
                    (Some(x), Some(y)) => bail!("{part}: the range ends have different media types ({x}, {y})"),
                    (Some(x), None) => (expand(&a[..a.len() - 2], b)?, None, Some(x)),
                    (None, Some(y)) => bail!("{part}: put the media type on the first label ({a}{y}..{b}, or {a}{y}..{} to prefer {y} but allow others)", &b[..b.len() - 2]),
                    (None, None) => (expand(a, b)?, None, None),
                }
            }
            None => match media_suffix(part) {
                Some(x) => (vec![part.to_string()], Some(x), None),
                None => (vec![part.to_string()], None, None),
            },
        };
        let range = names.len() > 1 || part.contains("..");
        let mut found = 0;
        for name in &names {
            let up = name.to_ascii_uppercase();
            let hits: Vec<&VolumeRow> = all
                .iter()
                .filter(|v| {
                    let b = v.barcode.to_ascii_uppercase();
                    if exact.is_some() {
                        b == up
                    } else {
                        b == up || (b.len() == up.len() + 2 && b.starts_with(&up) && media_suffix(&b).is_some())
                    }
                })
                .collect();
            if hits.is_empty() && !range {
                bail!("{name} is not a registered cartridge (see `ltoarc tape list`)");
            }
            found += hits.len().min(1);
            let preferred: Vec<&VolumeRow> = match &prefer {
                Some(p) => hits.iter().copied().filter(|v| media_suffix(&v.barcode).as_ref() == Some(p)).collect(),
                None => Vec::new(),
            };
            match (hits.len(), preferred.len()) {
                (0, _) => {}
                (1, _) => slots.push(Slot::One(hits[0])),
                (_, 1) => slots.push(Slot::One(preferred[0])),
                _ => slots.push(Slot::Several(up, hits)),
            }
        }
        if found == 0 {
            bail!("no registered cartridge in {part}");
        }
    }
    let ambiguous: Vec<String> = slots.iter().filter_map(|s| if let Slot::Several(n, _) = s { Some(n.clone()) } else { None }).collect();
    let pick = if ambiguous.is_empty() {
        None
    } else {
        let mut kinds: Vec<String> = slots
            .iter()
            .flat_map(|s| if let Slot::Several(_, v) = s { v.clone() } else { Vec::new() })
            .filter_map(|v| media_suffix(&v.barcode))
            .collect();
        kinds.sort();
        kinds.dedup();
        Some(choose(&ambiguous, &kinds)?)
    };
    let mut out: Vec<VolumeRow> = Vec::new();
    for s in slots {
        let v = match s {
            Slot::One(v) => v,
            Slot::Several(name, hits) => {
                let p = pick.as_deref().expect("chosen");
                *hits.iter().find(|v| media_suffix(&v.barcode).as_deref() == Some(p)).ok_or_else(|| anyhow!("{name} has no {p} cartridge"))?
            }
        };
        if !out.iter().any(|o| o.id == v.id) {
            out.push(v.clone());
        }
    }
    Ok(out)
}

/// The end of an open range starting at `a` (DC5001 or DC5001L5), without media identifier:
/// the numbers of the series (same prefix and number width) count up from `a` while each is
/// registered, in any generation, and the range ends before the first one that is not.
fn open_end(all: &[VolumeRow], a: &str) -> Result<String> {
    let base = match media_suffix(a) {
        Some(_) => &a[..a.len() - 2],
        None => a,
    };
    let digits = base.chars().rev().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        bail!("{a}..: the label has no number to count from");
    }
    let (prefix, num) = base.split_at(base.len() - digits);
    let upper = prefix.to_ascii_uppercase();
    let start: u64 = num.parse()?;
    let registered: std::collections::HashSet<u64> = all
        .iter()
        .filter_map(|v| {
            let b = v.barcode.to_ascii_uppercase();
            let b = match media_suffix(&b) {
                Some(_) => b[..b.len() - 2].to_string(),
                None => b,
            };
            let n = b.strip_prefix(&upper)?;
            (n.len() == digits && n.chars().all(|c| c.is_ascii_digit())).then(|| n.parse::<u64>().ok()).flatten()
        })
        .collect();
    if !registered.contains(&start) {
        bail!("{a}..: {upper}{start:0digits$} is not a registered cartridge, so the range has nothing to start from");
    }
    let mut last = start;
    while registered.contains(&(last + 1)) {
        last += 1;
    }
    Ok(format!("{prefix}{last:0digits$}"))
}

fn expand(a: &str, b: &str) -> Result<Vec<String>> {
    ltoarc_device::expand_barcode_range(&format!("{a}..{b}")).map_err(|e| anyhow!(e))
}

/// Make the cartridge loaded in `drive` ready to append a session to: label it if it is
/// blank, and recover it if a session was left open on it.
/// Whether cartridge `v` is to be an M8 (LTO-7 Type M): recorded so, or named with the M8
/// media identifier ([`crate::ctx::wants_m8`]). A blank one must be formatted as M8 before
/// anything is written to it: once written as a plain LTO-7, it can never become one.
fn recorded_m8(v: &VolumeRow) -> bool {
    crate::ctx::wants_m8(v)
}

/// Format the blank cartridge in `drive` as M8 (an LTO-8 drive does it), or refuse to go on:
/// writing it would make it a plain LTO-7 for good.
fn make_m8(ctx: &Ctx, drive: &mut dyn TapeDrive, barcode: &str) -> Result<()> {
    match m8::m8_status(drive)? {
        M8Status::AlreadyM8 => Ok(()),
        M8Status::Eligible => {
            crate::note!("{barcode} is recorded as LTO-7 M8: formatting it as M8 (9 TB) first ...");
            m8::format_m8(drive).with_context(|| format!("formatting {barcode} as M8"))?;
            ctx.cat.log_event("tape", barcode, "formatted as M8")?;
            crate::note!("{barcode} formatted as M8");
            Ok(())
        }
        M8Status::NotEligible(why) => bail!(
            "{barcode} is recorded as LTO-7 M8, but it cannot be formatted as M8 ({why}); nothing was written to it. \
             Is it an LTO-7 cartridge, in an LTO-8 drive?"
        ),
    }
}

/// With `overwrite` the cartridge is started afresh whatever it holds: relabelled, and what
/// the catalog had on it forgotten.
pub fn ready_for_append(ctx: &Ctx, d: &DriveRow, drive: &mut dyn TapeDrive, barcode: &str, pool: Option<String>, overwrite: &Overwrite) -> Result<VolumeRow> {
    let v = ctx.volume(barcode)?;
    if v.kind == "cleaning" {
        bail!("{barcode} is a cleaning cartridge");
    }
    if let Some(did) = overwrite.refuses(ctx, &v)? {
        bail!("another process {did} {barcode} meanwhile");
    }
    let overwrite = overwrite.on();
    if v.uuid.is_none() {
        return match inspect(drive)? {
            Content::Blank => {
                crate::note!("{barcode} is blank; labelling it");
                if recorded_m8(&v) {
                    make_m8(ctx, drive, barcode)?;
                }
                Ok(label_cartridge(ctx, d, drive, barcode, pool)?.0)
            }
            Content::Ltoarc(_) | Content::Foreign(_) if overwrite => {
                crate::note!("{barcode}: overwriting what it holds (not in this catalog)");
                Ok(label_cartridge(ctx, d, drive, barcode, pool)?.0)
            }
            Content::Ltoarc(l) => bail!("{barcode} holds ltoarc volume {} this catalog does not know; run `ltoarc tape scan {barcode}`", l.volume_uuid),
            Content::Foreign(why) => bail!("{barcode} holds data that is not ltoarc ({why}); `ltoarc tape init --force` would erase it"),
        };
    }
    if overwrite {
        let gone = ctx.cat.forget_volume(v.id)?;
        crate::note!("{barcode}: rewriting it from the start (forgot {gone} session(s) held only there)");
        ctx.cat.log_event("overwrite", barcode, &format!("{gone} session(s) forgotten"))?;
        return Ok(label_cartridge(ctx, d, drive, barcode, pool)?.0);
    }
    if v.state == "expired" {
        // Retention left nothing on it that is still needed: start it afresh.
        let gone = ctx.cat.forget_volume(v.id)?;
        crate::note!("{barcode} holds only expired sessions; relabelling it (forgot {gone} session(s) from the catalog)");
        return Ok(label_cartridge(ctx, d, drive, barcode, pool)?.0);
    }
    recover_if_needed(ctx, drive, &v)?;
    ctx.volume(barcode)
}

/// Recover a cartridge whose cartridge memory shows an unfinished session.
fn recover_if_needed(ctx: &Ctx, drive: &mut dyn TapeDrive, v: &VolumeRow) -> Result<()> {
    if !matches!(ltoarc_engine::vci::state(drive)?, ltoarc_engine::vci::State::Open(_)) {
        return Ok(());
    }
    crate::note!("{} has an unfinished session; recovering it first", v.barcode);
    let r = ltoarc_engine::recover::recover_volume(&ctx.cat, drive, v, &ctx.keys)?;
    print_recovery(&v.barcode, &r);
    ctx.cat.log_event("recover", &v.barcode, &r.state)?;
    Ok(())
}

fn print_recovery(barcode: &str, r: &ltoarc_engine::recover::Recovery) {
    match r.state.as_str() {
        "recovered" => crate::note!(
            "{barcode}: recovered the session from block {}: {} entries, {} chunks{}; new catalog at block {}",
            r.session_start.unwrap_or(0),
            r.scan.files,
            r.scan.chunks,
            if r.already_known { " (already in the catalog)" } else { "" },
            r.catalog_object.unwrap_or(0)
        ),
        "nothing written" => crate::note!("{barcode}: the open session wrote nothing; marked clean"),
        "clean" => crate::note!("{barcode}: clean, nothing to recover"),
        "unknown" => crate::note!("{barcode}: no ltoarc coherency record (written before ltoarc recorded one); nothing to recover"),
        "stale" => crate::note!("{barcode}: something other than ltoarc wrote to it after its last catalog; check it with `ltoarc tape scan`"),
        other => crate::note!("{barcode}: {other}"),
    }
    for e in r.scan.errors.iter().take(5).chain(&r.scan.notes) {
        crate::note!("  note: {e}");
    }
}

fn recover(ctx: &Ctx, barcode: &str, named: Option<&str>) -> Result<()> {
    let (_, mut drive) = load_rw(ctx, barcode, named)?;
    let v = ctx.volume(barcode)?;
    let r = ltoarc_engine::recover::recover_volume(&ctx.cat, &mut *drive, &v, &ctx.keys)?;
    print_recovery(barcode, &r);
    ctx.cat.log_event("recover", barcode, &r.state)?;
    Ok(())
}

/// Put the cartridges in the drives this process used back in their slots, as backup, copy,
/// verify and restore do when they are done (unless --keep-loaded): each goes to the slot it
/// came from, else the first free one. What goes wrong is reported, not returned: the
/// command's work is done.
pub fn put_back_all(ctx: &Ctx) {
    let drives = match ctx.cat.drives() {
        Ok(d) => d,
        Err(e) => {
            crate::note!("warning: cartridges left in the drives: {e:#}");
            return;
        }
    };
    for d in drives.iter().filter(|d| ctx.leases.holds(d)) {
        if let Err(e) = put_back(ctx, d) {
            crate::note!("warning: drive {}: cartridge left in it: {e:#}", d.name);
        }
    }
}

fn put_back(ctx: &Ctx, d: &DriveRow) -> Result<()> {
    let Some(lib_id) = d.library_id else { return Ok(()) };
    let Some(lib) = ctx.cat.library_by_id(lib_id)? else { return Ok(()) };
    let inv = ctx.read_inventory(&lib)?;
    let Some(bay) = crate::ctx::bay(d, &inv).map(i64::from) else { return Ok(()) };
    let Some(held) = inv.element(bay as u16).filter(|e| e.full) else { return Ok(()) };
    let holder = holder_of(ctx, &lib, held)?.ok_or_else(|| anyhow!("it holds a cartridge this catalog does not know"))?;
    let mut drive = ctx.open_drive(d)?;
    if let Some((name, dst)) = put_away(ctx, d, &mut *drive, &holder.barcode)? {
        crate::note!("put back  {name} in {} {}", lib.name, lib.element_name(dst));
    }
    Ok(())
}

/// The bay drive `d` is in now, by `lib`'s inventory `inv`.
fn bay_in(d: &DriveRow, lib: &LibraryRow, inv: &Inventory) -> Result<u16> {
    crate::ctx::bay(d, inv).ok_or_else(|| anyhow!("drive {} reports no bay in {}; run `ltoarc hw scan`", d.name, lib.name))
}

/// Have drive `d` (open as `drive`) unload cartridge `from`, so that the robot can take it; its
/// statistics are recorded first. Nothing to do when the drive has let go of it already.
fn eject(ctx: &Ctx, d: &DriveRow, drive: &mut dyn TapeDrive, from: Option<&str>) -> Result<()> {
    match drive.readiness() {
        Ok(Readiness::NoMedium) => return Ok(()),
        Ok(Readiness::NotReady(_)) => {}
        _ => ctx.snapshot(d, drive, from, "unload"),
    }
    match drive.unload() {
        Ok(()) | Err(DevError::NoMedium) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Take the cartridge drive `d` has let go of out of its bay: to `slot`, else to the slot it
/// came from, else to the first free one. The robot is held and `inv` was read since. Returns
/// the cartridge's name and the element it went to; None when the bay is empty.
///
/// `from` is the cartridge that should be there. When it is another one, that is said, and it
/// is put away if the catalog knows it. One the catalog does not know is not touched, except
/// for `tape unload` (`from` None), where the user asks for it.
fn clear_bay(ctx: &Ctx, d: &DriveRow, lib: &LibraryRow, changer: &mut dyn Changer, inv: &Inventory, from: Option<&str>, slot: Option<u16>) -> Result<Option<(String, i64)>> {
    let bay = bay_in(d, lib, inv)?;
    let Some(held) = inv.element(bay).filter(|e| e.full) else { return Ok(None) };
    let mut name = holder_of(ctx, lib, held)?.map(|v| v.barcode);
    if let Some(from) = from {
        let v = ctx.volume(from)?;
        if name.is_none() && held.barcode.is_none() && v.library_id == Some(lib.id) && v.element == Some(bay as i64) {
            // Its barcode could not be read in the drive.
            name = Some(v.barcode);
        }
        match &name {
            None => return Err(stranger(d, held)),
            Some(n) if n != from => crate::note!("note: drive {} holds {n}, not {from}", d.name),
            Some(_) => {}
        }
    }
    let dst = slot
        .or(held.source.filter(|s| inv.element(*s).is_some_and(|e| e.kind == ElementType::Storage && !e.full)))
        .or_else(|| inv.first_empty_slot().map(|e| e.address))
        .ok_or_else(|| anyhow!("{} has no free slot for {}", lib.name, name.as_deref().unwrap_or("the cartridge")))?;
    robot_move(ctx, lib, changer, name.as_deref(), bay, dst, &format!("unloaded from {} to {}", d.name, lib.element_name(dst as i64)))?;
    Ok(Some((name.or_else(|| held.barcode.clone()).unwrap_or_else(|| "cartridge".into()), dst as i64)))
}

/// Unload drive `d` (open as `drive`, its lease held) and put its cartridge `from` back in its
/// slot (or the first free one). Returns what was put back, and the element it went to; None
/// when the drive turned out to be empty.
pub fn put_away(ctx: &Ctx, d: &DriveRow, drive: &mut dyn TapeDrive, from: &str) -> Result<Option<(String, i64)>> {
    let lib_id = d.library_id.ok_or_else(|| anyhow!("drive {} is not in a library", d.name))?;
    let lib = ctx.cat.library_by_id(lib_id)?.ok_or_else(|| anyhow!("library {lib_id} missing from catalog"))?;
    crate::note!("unloading {from} from drive {} ...", d.name);
    eject(ctx, d, drive, Some(from))?;
    let (_arm, mut changer, inv) = ctx.hold_changer(&lib)?;
    clear_bay(ctx, d, &lib, &mut *changer, &inv, Some(from), None)
}

/// The error of an [`exchange`] whose next cartridge is in another drive: another process
/// loaded it since it was chosen. The catalog has it there now.
#[derive(Debug)]
pub struct Taken(String);

impl std::fmt::Display for Taken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Taken {}

/// Swap the cartridge in drive `d` (open as `drive`, its lease held) for `to`, which must be in
/// the same library: the old one, `from`, goes back to its slot (or the first free one). Fails
/// with [`Taken`], the drive unloaded but nothing moved, when `to` is in another drive: waiting
/// for that one with this one held could be for ever.
pub fn exchange(ctx: &Ctx, d: &DriveRow, drive: &mut dyn TapeDrive, from: &str, to: &str) -> Result<()> {
    let lib_id = d.library_id.ok_or_else(|| anyhow!("drive {} is not in a library, so it cannot change cartridges", d.name))?;
    let lib = ctx.cat.library_by_id(lib_id)?.ok_or_else(|| anyhow!("library {lib_id} missing from catalog"))?;
    if ctx.volume(to)?.library_id != Some(lib_id) {
        bail!("{to} is not in {} with drive {}; move it there (cross-library spanning comes with the scheduler)", lib.name, d.name);
    }
    crate::note!("unloading {from} from drive {} ...", d.name);
    eject(ctx, d, drive, Some(from))?;
    let (arm, mut changer, inv) = ctx.hold_changer(&lib)?;
    let next = ctx.volume(to)?;
    let el = find_in(ctx, &next, &lib, &inv).ok_or_else(|| anyhow!("{to} is not in {} any more; run `ltoarc tape register`", lib.name))?;
    let bay = bay_in(d, &lib, &inv)?;
    if el.address == bay {
        // In this very drive already.
        drop(arm);
        drive.load()?;
        return settle(ctx, d, drive, to);
    }
    if el.kind == ElementType::DataTransfer {
        let o = drive_in_bay(ctx, &lib, &inv, el.address, to)?;
        if next.element != Some(el.address as i64) {
            moved(ctx, to, &lib, el.address as i64, &format!("found in drive {}", o.name))?;
        }
        let who = ctx.leases.busy(&o)?.map_or(String::new(), |w| format!(", which {w} uses"));
        return Err(Taken(format!("{to} is in drive {}{who}", o.name)).into());
    }
    // A stop waiting for one of these moves ends after it: `from` back in its slot, `to` where
    // it was.
    clear_bay(ctx, d, &lib, &mut *changer, &inv, Some(from), None)?;
    crate::note!("moving {to} from {} {} to drive {} ...", lib.name, lib.element_name(el.address as i64), d.name);
    robot_move(ctx, &lib, &mut *changer, Some(to), el.address, bay, &format!("loaded into {}", d.name))?;
    drop(arm);
    settle(ctx, d, drive, to)
}

/// Pacing for a drive writing a media generation (None: full speed), from the configured
/// spec-sheet rates, and those rates.
pub fn pacing(
    ctx: &Ctx,
    d: &DriveRow,
    generation: &str,
    mode: ltoarc_engine::plan::PaceMode,
    source_rate: Option<f64>,
) -> Result<(ltoarc_engine::plan::Decision, ltoarc_engine::plan::DriveRates, &'static str)> {
    let (rates, from) = match ctx.drive_rates(d, generation)? {
        Some(r) => (r, "config"),
        None => (ltoarc_engine::plan::DriveRates::default_for(generation), "default"),
    };
    Ok((ltoarc_engine::plan::decide(mode, rates, source_rate), rates, from))
}

/// An attached drive that can write cartridge `bc`, in its library, that no other process
/// uses: an empty one, or the one that holds it already.
pub fn free_writer(ctx: &Ctx, bc: &str) -> Result<Option<DriveRow>> {
    let v = ctx.volume(bc)?;
    // (Callers keep full cartridges out unless they overwrite.)
    if !crate::ctx::usable(&v, true) {
        return Ok(None);
    }
    let Some(lib) = v.library_id else { return Ok(None) };
    let writers = ctx.writers(lib, &v)?;
    if writers.is_empty() {
        return Ok(None);
    }
    let lib_row = ctx.cat.library_by_id(lib)?.ok_or_else(|| anyhow!("library {lib} missing"))?;
    let (_arm, _, inv) = ctx.hold_changer(&lib_row)?;
    // In a drive already: that one or none.
    let at = find_in(ctx, &ctx.volume(bc)?, &lib_row, &inv).filter(|e| e.kind == ElementType::DataTransfer).map(|e| e.address);
    for d in writers {
        let Some(bay) = crate::ctx::bay(&d, &inv).and_then(|e| inv.element(e)) else { continue };
        if at.map_or(!bay.full, |a| a == bay.address) && ctx.leases.busy(&d)?.is_none() {
            return Ok(Some(d));
        }
    }
    Ok(None)
}

/// The first cartridge of `queue` that a free drive can write ([`free_writer`]; other than
/// drive `not`), taken off the queue, and that drive, its lease taken before another process
/// gets it.
fn next_writer(ctx: &Ctx, queue: &mut std::collections::VecDeque<String>, not: Option<i64>) -> Result<Option<(String, DriveRow)>> {
    for i in 0..queue.len() {
        let Some(d) = free_writer(ctx, &queue[i]).ok().flatten().filter(|d| Some(d.id) != not) else { continue };
        if ctx.leases.try_take(&d)? {
            return Ok(queue.remove(i).map(|bc| (bc, d)));
        }
    }
    Ok(None)
}

/// The rest of a tape set, handed out one cartridge at a time as a session's drives (lanes)
/// fill them. A lane's next cartridge goes into its own drive when that drive can write one
/// (the first such in set order), else into a free drive that can; cartridges no attached
/// drive can write are skipped. So are, while there are others, those another process uses.
pub struct TapeSet<'c> {
    pub ctx: &'c Ctx,
    /// The drive each lane is writing with.
    pub drives: Vec<DriveRow>,
    pub rest: std::collections::VecDeque<String>,
    pub pool: Option<String>,
    pub mode: ltoarc_engine::plan::PaceMode,
    pub source_rate: Option<f64>,
    /// Whether each cartridge is started afresh instead of appended to.
    pub overwrite: Overwrite,
}

impl TapeSet<'_> {
    fn usable(&self, bc: &str) -> Option<VolumeRow> {
        let v = self.ctx.volume(bc).ok()?;
        matches!(self.overwrite.refuses(self.ctx, &v), Ok(None)).then_some(v)
    }

    /// Where lane `lane` continues: (index in `rest`, the drive to move to if not its own).
    fn choose(&self, lane: usize) -> Result<Option<(usize, Option<DriveRow>)>> {
        let own = &self.drives[lane];
        for (i, bc) in self.rest.iter().enumerate() {
            let Some(v) = self.usable(bc) else { continue };
            // (One that is in another drive stays there: see below.)
            if v.library_id.is_some() && v.library_id == own.library_id && crate::ctx::access(own, &v) == Access::ReadWrite && self.ctx.in_drive(&v)?.is_none_or(|d| d.id == own.id) {
                return Ok(Some((i, None)));
            }
        }
        for (i, bc) in self.rest.iter().enumerate() {
            if self.usable(bc).is_none() {
                continue;
            }
            if let Some(d) = free_writer(self.ctx, bc)? {
                return Ok(Some((i, Some(d))));
            }
        }
        // One that another process uses, once it is done with it. Not with more drives held than
        // this lane's, which is given back first: two processes could wait for each other's.
        if self.ctx.leases.count() == 1 {
            for (i, bc) in self.rest.iter().enumerate() {
                let Some(v) = self.usable(bc) else { continue };
                if let Some(d) = self.ctx.in_drive(&v)?.filter(|d| d.id != own.id && d.state == "attached" && crate::ctx::access(d, &v) == Access::ReadWrite) {
                    return Ok(Some((i, Some(d))));
                }
            }
        }
        Ok(None)
    }
}

impl ltoarc_engine::backup::NextVolume for TapeSet<'_> {
    fn available(&mut self, lane: usize) -> bool {
        matches!(self.choose(lane), Ok(Some(_)))
    }

    fn next(&mut self, lane: usize, drive: &mut dyn TapeDrive, full: &VolumeRow) -> Result<ltoarc_engine::backup::Next> {
        let mut held = full.barcode.clone();
        // The drive the lane has moved to, if it has.
        let mut new_drive: Option<Box<dyn TapeDrive>> = None;
        let volume = loop {
            let (i, move_to) = self.choose(lane)?.ok_or_else(|| anyhow!("the tape set has no further cartridge"))?;
            let to = self.rest[i].clone();
            crate::note!("{held} is full; continuing on {to}");
            let now: &mut dyn TapeDrive = match &mut new_drive {
                Some(d) => &mut **d,
                None => &mut *drive,
            };
            match move_to {
                None => match exchange(self.ctx, &self.drives[lane], now, &held, &to) {
                    Err(e) if e.is::<Taken>() => {
                        // The catalog has it in that drive now, so it is not chosen again.
                        crate::note!("{e}");
                        continue;
                    }
                    r => r?,
                },
                Some(d2) => {
                    // Its lease now if it can be had, and not after the minute that putting this
                    // lane's cartridge away takes; else wait for it, with this lane's given back.
                    self.ctx.leases.try_take(&d2)?;
                    put_away(self.ctx, &self.drives[lane], now, &held)?;
                    self.ctx.leases.release(&self.drives[lane]);
                    let (d2, dr) = load_rw(self.ctx, &to, Some(&d2.name))?;
                    crate::note!("continuing in drive {}", d2.name);
                    self.drives[lane] = d2;
                    new_drive = Some(dr);
                }
            }
            self.rest.remove(i);
            // (Another process may have filled it, or written to it, while this one waited.)
            if self.usable(&to).is_some() {
                let now: &mut dyn TapeDrive = match &mut new_drive {
                    Some(d) => &mut **d,
                    None => &mut *drive,
                };
                break ready_for_append(self.ctx, &self.drives[lane], now, &to, self.pool.clone(), &self.overwrite)?;
            }
            held = to;
        };
        let generation = volume.generation.clone().unwrap_or_default();
        let share = self.source_rate.map(|r| r / self.drives.len() as f64);
        let (decision, _, _) = pacing(self.ctx, &self.drives[lane], &generation, self.mode, share)?;
        Ok(ltoarc_engine::backup::Next { volume, drive: new_drive, pace: decision.pace })
    }
}

fn rescan(ctx: &Ctx, library: Option<&str>, yes: bool) -> Result<()> {
    let libs = match library {
        Some(l) => vec![ctx.library(l)?],
        None => ctx.cat.libraries()?,
    };
    if !yes {
        println!("this makes {} re-scan every slot with the robot; re-run with --yes", libs.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(", "));
        return Ok(());
    }
    for l in libs {
        println!("re-scanning {} ...", l.name);
        let _arm = ctx.leases.changer(&l)?;
        ctx.open_changer(&l)?.rescan()?;
    }
    register(ctx, library)
}

/// Clean drive `d` with a cleaning cartridge of its library (`with`, or the first one found):
/// put away what it holds, load the cleaning cartridge, wait for the drive to finish and
/// unthread it, and put it back where it came from.
pub fn clean_drive(ctx: &Ctx, d: &DriveRow, with: Option<&str>) -> Result<()> {
    let lib_id = d.library_id.ok_or_else(|| anyhow!("drive {} is not in a library; clean it by hand", d.name))?;
    let lib = ctx.cat.library_by_id(lib_id)?.ok_or_else(|| anyhow!("library {lib_id} missing from catalog"))?;
    let mut drive = ctx.open_drive(d)?;
    let inv = ctx.read_inventory(&lib)?;
    let bay = bay_in(d, &lib, &inv)?;
    if let Some(held) = inv.element(bay).filter(|e| e.full) {
        let holder = holder_of(ctx, &lib, held)?.ok_or_else(|| stranger(d, held))?;
        put_away(ctx, d, &mut *drive, &holder.barcode)?;
    }
    let cv = {
        let (_arm, mut changer, inv) = ctx.hold_changer(&lib)?;
        let cleaners: Vec<VolumeRow> = ctx.cat.volumes()?.into_iter().filter(|v| v.kind == "cleaning" && v.library_id == Some(lib.id)).collect();
        let pick = cleaners
            .iter()
            .filter(|v| with.is_none_or(|w| v.barcode.eq_ignore_ascii_case(w)))
            .find_map(|v| ctx.find_element(v, &inv).filter(|e| e.kind != ElementType::DataTransfer).map(|e| (v.clone(), e)));
        let (cv, from) = pick.ok_or_else(|| match with {
            Some(w) => anyhow!("cleaning cartridge {w} is not in a slot of {}", lib.name),
            None => anyhow!("{} has no cleaning cartridge in a slot", lib.name),
        })?;
        crate::note!("cleaning drive {} with {} from {} ...", d.name, cv.barcode, lib.element_name(from.address as i64));
        robot_move(ctx, &lib, &mut *changer, Some(&cv.barcode), from.address, bay, &format!("loaded into {} to clean it", d.name))?;
        cv
    };
    // The drive cleans on its own and unthreads the cartridge when done.
    let started = std::time::Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        match drive.readiness() {
            Ok(Readiness::Ready) | Ok(Readiness::Becoming) if started.elapsed() < Duration::from_secs(600) => continue,
            Ok(Readiness::Ready) | Ok(Readiness::Becoming) => bail!("drive {} still busy with the cleaning cartridge after 10 minutes", d.name),
            _ => break,
        }
    }
    let _ = drive.unload();
    let back = {
        let (_arm, mut changer, inv) = ctx.hold_changer(&lib)?;
        clear_bay(ctx, d, &lib, &mut *changer, &inv, Some(&cv.barcode), None)?
    };
    let (_, back) = back.ok_or_else(|| anyhow!("{} is not in drive {} any more", cv.barcode, d.name))?;
    ctx.cat.log_event("clean", &d.name, &format!("cleaned with {} in {:.0} s", cv.barcode, started.elapsed().as_secs_f64()))?;
    ctx.snapshot(d, &mut *drive, None, "clean");
    crate::note!("drive {} cleaned; {} back in {}", d.name, cv.barcode, lib.element_name(back));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vols(names: &[&str]) -> Vec<VolumeRow> {
        names
            .iter()
            .enumerate()
            .map(|(i, b)| VolumeRow {
                id: i as i64 + 1,
                barcode: b.to_string(),
                generation: None,
                kind: "data".into(),
                state: "scratch".into(),
                uuid: None,
                pool: None,
                library_id: None,
                element: None,
                capacity_mb: None,
                registered_at: 0,
                updated_at: 0,
                notes: None,
                labelled: true,
                block_size: None,
            })
            .collect()
    }

    fn names(all: &[VolumeRow], spec: &str) -> Result<Vec<String>> {
        let mut never = |_: &[String], _: &[String]| -> Result<String> { bail!("asked") };
        Ok(resolve_set(all, spec, &mut never)?.into_iter().map(|v| v.barcode).collect())
    }

    #[test]
    fn ranges_with_and_without_media_type() {
        let all = vols(&["DC0001L8", "DC0001L6", "DC0002L8", "DC0003L6", "DC0004L5"]);
        // Typed at both ends: that type only.
        assert_eq!(names(&all, "DC0001L6..DC0004L6").unwrap(), ["DC0001L6", "DC0003L6"]);
        // Typed start: preferred where a number has several, others allowed.
        assert_eq!(names(&all, "DC0001L8..DC0004").unwrap(), ["DC0001L8", "DC0002L8", "DC0003L6", "DC0004L5"]);
        assert_eq!(names(&all, "DC0001L6..DC0003").unwrap(), ["DC0001L6", "DC0002L8", "DC0003L6"]);
        // Untyped: ask when a number is registered in several generations.
        assert!(names(&all, "DC0001..DC0004").unwrap_err().to_string().contains("asked"));
        assert_eq!(names(&all, "DC0002..DC0004").unwrap(), ["DC0002L8", "DC0003L6", "DC0004L5"]);
        let mut pick = |n: &[String], k: &[String]| -> Result<String> {
            assert_eq!((n, k), (&["DC0001".to_string()][..], &["L6".to_string(), "L8".to_string()][..]));
            Ok("L6".into())
        };
        let got: Vec<String> = resolve_set(&all, "DC0001..DC0003", &mut pick).unwrap().into_iter().map(|v| v.barcode).collect();
        assert_eq!(got, ["DC0001L6", "DC0002L8", "DC0003L6"]);
        // Single names.
        assert_eq!(names(&all, "DC0004, DC0002L8").unwrap(), ["DC0004L5", "DC0002L8"]);
        assert!(names(&all, "DC0001").is_err());
        assert!(names(&all, "DC0002L6").unwrap_err().to_string().contains("not a registered"));
        assert!(names(&all, "DC0001..DC0004L8").unwrap_err().to_string().contains("first label"));
        assert!(names(&all, "DC0001L8..DC0004L6").unwrap_err().to_string().contains("different media types"));
        // Open-ended: counts up while the numbers are registered.
        assert_eq!(names(&all, "DC0002..").unwrap(), ["DC0002L8", "DC0003L6", "DC0004L5"]);
        assert_eq!(names(&all, "DC0001L6..").unwrap(), ["DC0001L6", "DC0002L8", "DC0003L6", "DC0004L5"]);
        assert!(names(&all, "DC0009..").unwrap_err().to_string().contains("DC0009 is not a registered cartridge"));
    }

    #[test]
    fn open_range_stops_at_the_first_gap() {
        let all = vols(&["DC1001L7", "DC1003L7", "DC8001L7", "DC8002L7", "DC80010L7", "OS1002L7"]);
        // No DC1002: DC1003 and the DC8000s are not part of it.
        assert_eq!(names(&all, "DC1001L7..").unwrap(), ["DC1001L7"]);
        assert_eq!(names(&all, "DC1001..").unwrap(), ["DC1001L7"]);
        assert_eq!(names(&all, "DC8001L7..").unwrap(), ["DC8001L7", "DC8002L7"]);
        assert_eq!(names(&all, "dc8001..").unwrap(), ["DC8001L7", "DC8002L7"]);
        assert!(names(&all, "DC1002L7..").unwrap_err().to_string().contains("not a registered"));
        // A list still joins separate runs.
        assert_eq!(names(&all, "DC1001..,DC8001..").unwrap(), ["DC1001L7", "DC8001L7", "DC8002L7"]);
    }

    /// A simulated library with two LTO-8 drives, two cartridges without barcode (BARE1 in
    /// slot 1, BARE2 in slot 2) and one with (DC8001L8 in slot 3).
    fn library(dir: &std::path::Path) -> Ctx {
        use ltoarc_device::sim::{DriveSpec, LibrarySpec, SimWorld, TapeSpec, WorldSpec};
        let tape = |barcode: Option<&str>| TapeSpec {
            barcode: barcode.map(str::to_string),
            cartridge: Generation::Lto8,
            kind: ltoarc_device::MediaKind::Data,
            capacity: Some(64 << 20),
            slot: None,
        };
        let lib = LibrarySpec {
            name: "lib1".into(),
            slots: 5,
            ie_slots: 0,
            drives: vec![DriveSpec::new(Generation::Lto8), DriveSpec::new(Generation::Lto8)],
            tapes: vec![tape(None), tape(None), tape(Some("DC8001L8"))],
        };
        let world = dir.join("world");
        SimWorld::create(&world, &WorldSpec { libraries: vec![lib], standalone: Vec::new() }).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "").unwrap();
        let ctx = Ctx::open(Some(dir.join("cat.db")), Some(cfg), vec![world], true, &[]).unwrap();
        crate::hw::run(&ctx, crate::hw::HwCmd::Scan).unwrap();
        register(&ctx, None).unwrap();
        for (slot, name) in [("1", "BARE1"), ("2", "BARE2")] {
            register_unlabelled(&ctx, None, slot, name, Some("LTO-8")).unwrap();
        }
        ctx
    }

    fn at(ctx: &Ctx, bc: &str) -> String {
        ctx.location(&ctx.volume(bc).unwrap()).unwrap()
    }

    #[test]
    fn exchange_goes_by_what_the_library_shows() {
        let _one = crate::hold::ONE_AT_A_TIME.lock();
        let t = tempfile::tempdir().unwrap();
        let ctx = library(t.path());
        let lib = ctx.library("lib1").unwrap();
        let (d1, mut one) = load(&ctx, "BARE1", Some("lto8-1")).unwrap();
        let (d2, mut two) = load(&ctx, "BARE2", Some("lto8-2")).unwrap();
        // The next cartridge is in the other drive: said, and nothing moved.
        let e = exchange(&ctx, &d1, &mut *one, "BARE1", "BARE2").unwrap_err();
        assert!(e.is::<Taken>() && e.to_string() == "BARE2 is in drive lto8-2", "{e:#}");
        assert_eq!((at(&ctx, "BARE1").as_str(), at(&ctx, "BARE2").as_str()), ("lib1 (drive lto8-1)", "lib1 (drive lto8-2)"));
        // Another cartridge than the one thought to be there: put away under its own name.
        exchange(&ctx, &d2, &mut *two, "DC8001L8", "DC8001L8").unwrap();
        assert_eq!((at(&ctx, "BARE2").as_str(), at(&ctx, "DC8001L8").as_str()), ("lib1 slot 2", "lib1 (drive lto8-2)"));
        // An empty drive: nothing to put back.
        assert_eq!(put_away(&ctx, &d1, &mut *one, "BARE1").unwrap(), Some(("BARE1".to_string(), lib.slot_address(1).unwrap())));
        assert_eq!(put_away(&ctx, &d1, &mut *one, "BARE1").unwrap(), None);
        exchange(&ctx, &d1, &mut *one, "BARE1", "BARE2").unwrap();
        assert_eq!((at(&ctx, "BARE1").as_str(), at(&ctx, "BARE2").as_str()), ("lib1 slot 1", "lib1 (drive lto8-1)"));
        // One the catalog does not know stays where it is.
        ctx.cat.delete_volume(ctx.volume("BARE2").unwrap().id).unwrap();
        let e = exchange(&ctx, &d1, &mut *one, "DC8001L8", "BARE1").unwrap_err();
        assert!(e.to_string().starts_with("drive lto8-1 holds a cartridge which this catalog does not know"), "{e:#}");
        assert_eq!(at(&ctx, "BARE1"), "lib1 slot 1");
        // Of a set, a free drive takes only a cartridge that is in no other one.
        assert_eq!(free_writer(&ctx, "DC8001L8").unwrap().unwrap().name, "lto8-2");
        assert!(free_writer(&ctx, "BARE1").unwrap().is_none());
        unload(&ctx, Some("lto8-1"), None).unwrap();
        assert_eq!(free_writer(&ctx, "BARE1").unwrap().unwrap().name, "lto8-1");
    }

    /// A robot that says it failed, after putting the cartridge in `ends` (None: not moving it).
    struct Clumsy {
        robot: Box<dyn Changer>,
        ends: Option<u16>,
    }

    impl Changer for Clumsy {
        fn info(&self) -> &ltoarc_device::ChangerInfo {
            self.robot.info()
        }
        fn inventory(&mut self) -> ltoarc_device::Result<Inventory> {
            self.robot.inventory()
        }
        fn move_medium(&mut self, src: u16, _dst: u16) -> ltoarc_device::Result<()> {
            if let Some(e) = self.ends {
                self.robot.move_medium(src, e)?;
            }
            Err(DevError::Invalid("gripper error".into()))
        }
        fn rescan(&mut self) -> ltoarc_device::Result<()> {
            self.robot.rescan()
        }
    }

    #[test]
    fn a_failed_move_leaves_the_catalog_right() {
        let _one = crate::hold::ONE_AT_A_TIME.lock();
        let t = tempfile::tempdir().unwrap();
        let ctx = library(t.path());
        let lib = ctx.library("lib1").unwrap();
        let slot = |n: i64| lib.slot_address(n).unwrap() as u16;
        let fail = |bc: &str, from: i64, to: i64, ends: Option<i64>| {
            let (_arm, robot, _) = ctx.hold_changer(&lib).unwrap();
            let mut c = Clumsy { robot, ends: ends.map(slot) };
            let e = robot_move(&ctx, &lib, &mut c, Some(bc), slot(from), slot(to), "moved").unwrap_err();
            assert!(format!("{e:#}").contains("gripper error"), "{e:#}");
            at(&ctx, bc)
        };
        // Not moved, moved all the same, and put down elsewhere; without a barcode and with one.
        assert_eq!(fail("BARE1", 1, 4, None), "lib1 slot 1");
        assert_eq!(fail("BARE1", 1, 4, Some(4)), "lib1 slot 4");
        assert_eq!(fail("BARE1", 4, 1, Some(5)), "lib1 slot 5");
        assert_eq!(fail("DC8001L8", 3, 1, Some(4)), "lib1 slot 4");
        assert_eq!(at(&ctx, "BARE2"), "lib1 slot 2");
    }
}

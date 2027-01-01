//! Native BED saves use physical fields and current rows. Only this path may
//! replace an opened BED. Delimited exports keep the general source guard.
use std::{
    borrow::Cow,
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    widgets::{Clear, Paragraph},
};

use super::{
    App, AppAction, Mode, ex, genomic, review::ExportTarget, theme::Theme, widgets::wrap_to_width,
};
use crate::{
    table::{BioFormat, DataTable, RowCoordinates},
    writer::{ExportScope, OverwritePolicy, commit_file_atomically, is_same_path},
};

#[cfg(test)]
mod tests;

pub(super) fn is_bed(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bed"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    id: (u64, u64),
}

impl Stamp {
    fn read(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let path = path.canonicalize()?;
        let meta = path.metadata()?;
        if !meta.is_file() || !is_bed(&path) {
            return Err(io::Error::other("Use a regular, uncompressed .bed file"));
        }
        Ok(Self {
            path,
            size: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            id: (meta.dev(), meta.ino()),
        })
    }

    fn inspect(path: &Path) -> io::Result<Option<Self>> {
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let stamp = Self::read(path)?;
        let (_, codec) = crate::compress::peek_compression(&mut File::open(&stamp.path)?)?;
        if codec != crate::compress::Compression::None {
            return Err(io::Error::other(
                "Compressed input. Choose a new uncompressed .bed path.",
            ));
        }
        Ok(Some(stamp))
    }

    fn verify(&self, path: &Path) -> Result<(), String> {
        if Self::read(path).as_ref().ok() != Some(self) {
            return Err("BED target changed on disk. Reopen it or save to a new file.".into());
        }
        Ok(())
    }
}

/// The source and a :saveas copy may be at different points in undo history.
/// Keep only the identity and shape of each, independent of the last TSV export.
#[derive(Debug)]
pub(super) struct Baseline {
    stamp: Stamp,
    coordinates: RowCoordinates,
    count: usize,
    width: usize,
    order: Option<Arc<[u32]>>,
}

impl Baseline {
    pub(super) fn opened(table: &DataTable, path: Option<&Path>) -> Option<Self> {
        let path = path?;
        if table.bio_format() != BioFormat::Bed || !is_bed(path) {
            return None;
        }
        Some(Self {
            stamp: Stamp::read(path).ok()?,
            coordinates: table.row_coordinates(),
            count: table.num_rows(),
            width: table.base_num_cols(),
            order: None,
        })
    }

    fn matches(&self, table: &DataTable, rows: &[u32]) -> bool {
        self.width == table.base_num_cols()
            && table.matches_row_coordinates(&self.coordinates)
            && self.count == rows.len()
            && match &self.order {
                Some(previous) => previous.as_ref() == rows,
                None => rows.iter().copied().eq(0..self.count as u32),
            }
    }
}

pub(super) fn source_target(app: &App) -> Option<&Path> {
    let path = app.source_path.as_deref()?;
    (app.member.is_none()
        && app.table.bio_format() == BioFormat::Bed
        && app.effective_protected_bio_format() == BioFormat::Bed
        && app.table.headers().is_some()
        && app.bed_source.is_some()
        && is_bed(path))
    .then_some(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Write,
    SaveAs,
    Quit,
    Export,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    target: PathBuf,
    scope: ExportScope,
    kind: Kind,
    stamp: Stamp,
    epoch: u64,
    detail: String,
    warning: String,
}

fn same_source(app: &App, path: &Path) -> bool {
    app.source_path
        .as_deref()
        .is_some_and(|p| is_same_path(p, path))
}

pub(super) fn policy(
    app: &App,
    path: &Path,
    bang: bool,
    kind: Kind,
) -> Result<OverwritePolicy, String> {
    ex::check_target_access(app, path)?;
    if !is_bed(path) || app.table.bio_format() != BioFormat::Bed || app.view().transposed {
        return Err("Open an untransposed BED table and choose a .bed file".into());
    }
    if app.table.headers().is_none() {
        return Err("Reopen BED without -H before saving native records".into());
    }
    let source = same_source(app, path);
    let default = app
        .save_target
        .as_deref()
        .is_some_and(|p| is_same_path(p, path));
    if source {
        if source_target(app).is_none() {
            return Err("Protected input. Save to a new .bed file.".into());
        }
        if kind == Kind::Export && !bang {
            return Err("Use :w to save the original BED, or :bed write copy.bed".into());
        }
    } else {
        crate::writer::check_native_bio_overwrite_protected(
            app.protected_source.as_ref(),
            app.source_path.as_deref(),
            app.effective_protected_bio_format(),
            path,
        )?;
    }
    if default && !app.save_target.as_deref().is_some_and(is_bed) {
        return Err("Default output uses a different format. Choose a new .bed path.".into());
    }
    if source || (default && kind != Kind::Export) || bang {
        Ok(OverwritePolicy::Replace)
    } else if path.exists() {
        Err(format!(
            "File exists: {}. Use ! to replace it.",
            path.display()
        ))
    } else {
        Ok(OverwritePolicy::CreateNew)
    }
}

pub(super) fn save(
    app: &mut App,
    path: &Path,
    scope: ExportScope,
    bang: bool,
    kind: Kind,
) -> Result<String, String> {
    write(app, path, scope, bang, kind, None)
}

fn write(
    app: &mut App,
    path: &Path,
    scope: ExportScope,
    bang: bool,
    kind: Kind,
    confirmed: Option<&Stamp>,
) -> Result<String, String> {
    let policy = policy(app, path, bang, kind)?;
    if kind != Kind::Export
        && let ExportScope::RectBlock { c1, c2, .. } = scope
        && (c1 != 0 || c2 + 1 != app.view().col_order.len())
    {
        return Err(
            "BED needs whole records. Select rows with V or export selected columns to TSV.".into(),
        );
    }
    let rows = genomic::row_scope(app, Some(scope))?;
    if rows.is_empty() {
        return Err("No BED records to write. Check the filter or selection.".into());
    }
    let source = same_source(app, path);
    let destination = ExportTarget::new(app, path);
    let prior = if source {
        app.bed_source.as_ref()
    } else if destination.default {
        app.bed_copy.as_ref()
    } else {
        None
    };
    if prior.is_none() && (source || destination.default) {
        return Err("Cannot verify the previous BED file. Save to a new path.".into());
    }
    let stamp = Stamp::inspect(path).map_err(|e| format!("Cannot inspect BED target: {e}"))?;
    if confirmed
        .into_iter()
        .chain(prior.map(|b| &b.stamp))
        .any(|expected| Some(expected) != stamp.as_ref())
    {
        return Err("BED target changed on disk. Reopen it or save to a new file.".into());
    }

    let full_rows = rows.len() + app.view().removed_records.len() == app.table.num_rows();
    let omitted = genomic::missing_native_edits(app, rows);
    let covers = !omitted && scope == ExportScope::AllVisible && !app.table.has_extra_cols();
    if kind == Kind::Quit && !covers {
        return Err(
            "Cannot quit with edits or a partial BED export. Save the full table first.".into(),
        );
    }
    let width = app.table.base_num_cols();
    // Also protect a previous :w copy even if it never became the default.
    let destructive = match prior {
        Some(base) => !base.matches(&app.table, rows) || omitted,
        None => {
            app.table.is_genomic_result()
                || rows.len() != app.table.num_rows()
                || omitted
                || destination.other_bed_result(app)
        }
    };
    if destructive
        && confirmed.is_none()
        && let Some(version) = stamp.as_ref()
    {
        if !bang {
            return Err("BED would change records. Use :w! to review or :saveas new.bed.".into());
        }
        emit(&app.table, rows, &mut io::sink()).map_err(|e| e.to_string())?;
        let detail = match prior {
            Some(base) => format!(
                "{} → {} records   BED{} → BED{}",
                base.count,
                rows.len(),
                base.width,
                width
            ),
            None => format!("Overwrite with {} BED{width} records", rows.len()),
        };
        let warning = match prior {
            Some(base) if base.width > width => {
                let fields = crate::table::bed_headers_for_format(BioFormat::Bed, base.width);
                format!("Removed: {}", fields[width..].join(", "))
            }
            _ if omitted => "Edits outside the export remain unsaved".into(),
            _ if app.table.is_genomic_result() => {
                "Transformed intervals replace the previous records".into()
            }
            _ => "The current rows and order will replace the file".into(),
        };
        app.mode = Mode::ConfirmBed(Box::new(Confirmation {
            target: path.to_owned(),
            scope,
            kind,
            stamp: version.clone(),
            epoch: app.view_epoch,
            detail,
            warning,
        }));
        return Ok("Confirm BED overwrite · y overwrite · n/Esc cancel".into());
    }
    let count = rows.len();
    let policy = if stamp.is_none() {
        OverwritePolicy::CreateNew
    } else {
        policy
    };
    commit_file_atomically(path, policy, |file| {
        let mut out = BufWriter::new(file);
        emit(&app.table, rows, &mut out)?;
        out.flush()?;
        if let Some(version) = &stamp {
            version.verify(path).map_err(io::Error::other)?;
        }
        Ok(count)
    })
    .map_err(|e| format!("BED write failed: {e}"))?;
    let default = destination.default || kind == Kind::SaveAs;
    if source || default {
        let order = if count == app.table.num_rows() && rows.iter().copied().eq(0..count as u32) {
            None
        } else if scope == ExportScope::AllVisible {
            Some(Arc::clone(&app.view().row_indices))
        } else {
            Some(Arc::from(rows))
        };
        let saved = || {
            Baseline::opened(&app.table, Some(path)).map(|mut b| {
                b.count = count;
                b.order = order.clone();
                b
            })
        };
        if source {
            app.bed_source = saved();
        }
        if default {
            app.bed_copy = saved();
        }
    }
    app.ex_live_caches.borrow_mut().clear_io_caches();
    if kind == Kind::SaveAs {
        app.save_target = Some(path.to_owned());
        app.save_target_delimiter = None;
    }
    destination.finish(app, path, None, full_rows && covers, covers);
    // A confirmed filtered replacement intentionally saves the current view.
    // It cannot become a full :diffself baseline for the excluded records.
    if confirmed.is_some() && !full_rows && covers {
        app.history.mark_file_saved(&app.table, path, None);
    }
    let note = if omitted || app.table.has_extra_cols() {
        " · extra columns or excluded edits remain unsaved. Use :w copy.tsv"
    } else if scope != ExportScope::AllVisible {
        " · range only"
    } else {
        ""
    };
    Ok(format!(
        "Wrote {count} BED{width} records to {}{note}",
        path.display()
    ))
}

fn emit(table: &DataTable, rows: &[u32], out: &mut impl Write) -> io::Result<()> {
    // The loader keeps physical spans even for edited rows. Copy only the
    // gaps (header, track lines, comments and line endings) around them.
    let layout =
        if rows.len() == table.num_rows() && rows.iter().copied().eq(0..table.num_rows() as u32) {
            table.bed_layout()
        } else {
            None
        };
    if layout.is_none() {
        for line in table.meta_lines() {
            writeln!(out, "{line}")?;
        }
    }
    let width = table.base_num_cols();
    let mut fields = Vec::new();
    let mut offset = 0;
    for &row in rows {
        table.base_row_prefix_into(row as usize, width, &mut fields);
        let bad = |reason: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("BED record {}: {reason}", u64::from(row) + 1),
            )
        };
        let (start, end) = genomic::bed_coordinates(&fields, row)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if fields.len() != width || fields.iter().any(|f| f.is_empty()) {
            return Err(bad("inconsistent field count or empty field"));
        }
        if fields
            .iter()
            .any(|f| f.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n' | 0)))
        {
            return Err(bad("field contains a delimiter or control character"));
        }
        validate_optional(&fields, start, end).map_err(bad)?;
        if let Some((text, spans)) = layout {
            let (a, b) = spans[row as usize];
            out.write_all(&text.as_bytes()[offset..a as usize])?;
            offset = b as usize;
        }
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                out.write_all(b"\t")?;
            }
            out.write_all(field.as_bytes())?;
        }
        if layout.is_none() {
            out.write_all(b"\n")?;
        }
    }
    if let Some((text, _)) = layout {
        out.write_all(&text.as_bytes()[offset..])?;
    }
    Ok(())
}

fn validate_optional(fields: &[Cow<'_, str>], start: u64, end: u64) -> Result<(), &'static str> {
    let number = |s: &str| s.parse::<u64>().ok();
    if let Some(score) = fields.get(4)
        && score != "."
        && number(score).is_none_or(|n| n > 1000)
    {
        return Err("invalid score (expected 0..1000 or .)");
    }
    if fields
        .get(5)
        .is_some_and(|v| !matches!(v.as_ref(), "+" | "-" | "."))
    {
        return Err("invalid strand (expected +, - or .)");
    }
    if let Some(value) = fields.get(6) {
        let thick = number(value)
            .filter(|n| (start..=end).contains(n))
            .ok_or("invalid thickStart")?;
        if fields
            .get(7)
            .is_some_and(|v| number(v).is_none_or(|n| !(thick..=end).contains(&n)))
        {
            return Err("invalid thickEnd");
        }
    }
    if let Some(rgb) = fields.get(8)
        && rgb != "0"
        && (rgb.split(',').count() != 3 || rgb.split(',').any(|c| c.parse::<u8>().is_err()))
    {
        return Err("invalid itemRgb");
    }
    if let Some(blocks) = fields.get(9) {
        let count = blocks
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or("invalid blockCount")?;
        let [sizes, starts, ..] = &fields[10..] else {
            return Err("missing BED block lists");
        };
        let mut sizes = sizes.strip_suffix(',').unwrap_or(sizes).split(',');
        let mut starts = starts.strip_suffix(',').unwrap_or(starts).split(',');
        let mut last = 0;
        for i in 0..count {
            let pos = starts
                .next()
                .and_then(number)
                .ok_or("invalid blockStarts")?;
            let size = sizes.next().and_then(number).ok_or("invalid blockSizes")?;
            if (i == 0 && pos != 0) || pos < last || size == 0 {
                return Err("invalid or overlapping BED blocks");
            }
            last = pos.checked_add(size).ok_or("invalid BED block end")?;
        }
        if last != end - start || starts.next().is_some() || sizes.next().is_some() {
            return Err("inconsistent blockCount or block end");
        }
    }
    Ok(())
}

pub(super) fn handle(app: &mut App, key: KeyEvent) -> AppAction {
    if key.kind != KeyEventKind::Press
        || !key.modifiers.is_empty()
        || !matches!(key.code, KeyCode::Char('y' | 'n') | KeyCode::Esc)
    {
        return AppAction::Continue;
    }
    if key.code == KeyCode::Char('y')
        && let Mode::ConfirmBed(pending) = &app.mode
        && pending
            .lines(app.last_term_w.get(), app.last_term_h.get())
            .is_none()
    {
        return AppAction::Continue;
    }
    let Mode::ConfirmBed(pending) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        unreachable!()
    };
    if key.code != KeyCode::Char('y') || app.view_epoch != pending.epoch {
        app.status_msg = Some("BED overwrite cancelled".into());
        return AppAction::Continue;
    }
    match write(
        app,
        &pending.target,
        pending.scope,
        true,
        pending.kind,
        Some(&pending.stamp),
    ) {
        Ok(msg) => {
            app.status_msg = Some(msg);
            if pending.kind == Kind::Quit {
                return AppAction::Quit;
            }
        }
        Err(e) => app.status_msg = Some(e),
    }
    AppAction::Continue
}

impl Confirmation {
    /// Don't allow confirmation when a small pane hides the path or the loss warning.
    fn lines(&self, width: u16, height: u16) -> Option<Vec<String>> {
        let width = usize::from(width.min(82).saturating_sub(2));
        if width < 26 {
            return None;
        }
        let path = self.target.to_string_lossy();
        let mut lines = wrap_to_width(&path, width);
        if lines.len() > 1
            && let Some((directory, file)) = path.rsplit_once(std::path::MAIN_SEPARATOR)
        {
            lines = wrap_to_width(&format!("{directory}{}", std::path::MAIN_SEPARATOR), width);
            lines.extend(wrap_to_width(file, width));
        }
        lines.extend(wrap_to_width(&self.detail, width));
        lines.extend(wrap_to_width(&self.warning, width));
        lines.push("[y] Overwrite  [n] Cancel".into());
        (lines.len() + 2 <= usize::from(height)).then_some(lines)
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        let Some(lines) = self.lines(area.width, area.height) else {
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new("Resize to confirm BED overwrite or Esc to cancel")
                    .wrap(ratatui::widgets::Wrap { trim: true }),
                area,
            );
            return;
        };
        let w = area.width.min(82);
        let h = lines.len() as u16 + 2;
        let rect = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let block = theme.modal_block(" Overwrite BED? ", theme.accent_yellow);
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        frame.render_widget(
            Paragraph::new(lines.join("\n")).style(theme.base_style()),
            inner,
        );
    }
}

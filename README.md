# ViTab

[简体中文](README.zh-CN.md) · [Watch the offline demos](examples/demos/README.md) · [Download v0.4.0](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.4.0)

**View, filter, and edit tabular data in the terminal.**

Lightweight. Keyboard-driven. Built for large tables.

Open a CSV, TSV, Excel workbook, or compressed GFF file. Find records, read long fields, and export the result.

- **Narrow a wide table.** Use `C` to pick and reorder columns, then `F` to [try a filter](#write-filters). Press `u` to undo a step.
- **See which rows make up a count.** Press `K` on a column to see its [frequencies or distribution](#count-values-and-open-the-rows-behind-a-count). Press Enter on a value or bin to open the matching rows.
- **Repeat an interactive workflow from the shell.** Use `:cli` to copy a [shell command for a replayable view](#run-a-repeatable-pipeline). Check it before running it with another file.

[Install and try a CSV](#quick-start) · [Supported inputs](#open-files) · [Compare two files by key](#compare-two-files) · [Export](#export) · [Key reference](#key-reference)

Press `F1` for help in the grid. In the filter editor, use Tab to complete a column reference or value from the current table.

## Quick start

### Install with Homebrew

On macOS or 64-bit Linux (x86_64 or ARM64), Homebrew selects the matching executable and installs `vitab`, its `vitdiff` and `vitabdiff` aliases, and shell completions.

```bash
brew install activationenergy/tap/vitab
```

To upgrade, run `brew update` and `brew upgrade vitab`. Check that both `vitab --version` and `vitdiff --version` report `0.4.0`.

For a manual installation, get the [v0.4.0 downloads](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.4.0) and `SHA256SUMS.txt`. On macOS, choose `arm64` for Apple silicon, `x86_64` for Intel or `universal` for both. Compare `shasum -a 256 FILENAME` with the matching entry before unpacking. Run `./vitab` inside the extracted directory.

### Run a single file on Linux

Run `uname -m`, then open the [download directory](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab) and choose a version. For `x86_64`, download the file ending in `-linux-x86_64`. For `aarch64` or `arm64`, choose `-linux-arm64`. Save it as `vitab` and run the following commands in its directory.

```sh
chmod +x ./vitab
./vitab --version
```

The executable is statically linked. Use `./vitab --diff base.tsv other.tsv` to compare files. To edit in external Vim, install `vim` on your `PATH`.

### Install from source

In a terminal, go to the folder containing `Cargo.toml` and run these commands with a current stable Rust toolchain.

```bash
cargo install --path . --locked
vitab --version
```

If you prefer to run the build in place, use `cargo build --release --locked` and replace `vitab` in the examples with `./target/release/vitab`.

### Search, edit, and save a small table

Try this with your own CSV, or create a three-row practice file in your shell.

```bash
mkdir -p vitab-output
printf 'id,item,status\nA01,Notebook,pending\nA02,Pen,ready\nA03,Folder,pending\n' > vitab-output/orders.csv
vitab vitab-output/orders.csv
```

1. Use the arrow keys to move. Press **Enter** on a row to read its fields, then **q** to return to the grid.
2. Type `/pending` and press **Enter** to find a match. Press `n` to go to the next match. Press `g=` to keep both matching rows, then `q` to restore all three. Search moves the cursor. Filtering changes which rows you see.
3. Press `gg` to return to the first data row. Run `:s/pending/reviewed/c` and press `y` to confirm. The first order is now `reviewed`; the other `pending` order stays as it was. Press `u` to undo or `Ctrl+r` to redo.
4. Run `:w vitab-output/orders-reviewed.csv` to save the current view to a new file. Run `:q` to exit. The original `orders.csv` is still available for another run.

Run commands starting with `:` inside ViTab and press **Enter**. Use Shift for uppercase shortcuts, and press the keys in a sequence such as `gg` one after the other. Press **F1** or run `:help`, then use `/` to find a key or command.

### Follow the workbook demos

Open the bundled [GRCh38.p14 workbook](examples/GRCh38.p14_genomic.gff.example.xlsx). The `book` variable is used by later examples. Set it again if you open a new terminal.

```bash
book=examples/GRCh38.p14_genomic.gff.example.xlsx
vitab "$book"
```

Shell examples use Bash or Zsh syntax. In Fish, write `set book examples/GRCh38.p14_genomic.gff.example.xlsx` and use `set` in the same way for `bed` and `vcf` below.

Try these steps in ViTab. The arrow keys work throughout the grid.

1. Press **Enter** on the first row to read all its fields, including `attributes`. Press **q** to return to the grid.
2. Press **g**, then **c**, type `type` and press **Enter**. The cursor lands on the column that contains `gene` in the first row.
3. Press **=** to keep rows with that value. You should see **42 of 5,328 rows**. Press **q** to remove that filter.

The five offline demos cover consecutive column picks and filters, comparing rows, comparing two files in split panes, drilling into counts, and matching extracted fields to a list. Each recording has step markers and captions. [Open the demo guide](examples/demos/README.md)

The `[Original protected]` indicator means ViTab keeps the original workbook intact. In the active sheet, use `o` / `O` to add rows, `yyp` to duplicate a row, or paste several rows. Press `u` to undo. Save edits with `:saveas edited.tsv` or export the current view with `:w! edited.xlsx`. The XLSX export contains one sheet of values and omits formulas, formatting and other sheets. [Export options](#export)

The workbook uses public GRCh38.p14 reference annotations. You can also open the same records directly from the [compressed GFF](examples/GRCh38.p14_genomic.gff.example.gz). [NCBI GRCh38.p14](https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14)

Next, try [reading and comparing rows](#read-and-compare-records), [extracting nested fields](#extract-columns), or [working with BED, SAM, and VCF](#bed-and-vcf). For input, terminal, or save issues, see [Troubleshooting](#troubleshooting).

## Open files

Use quotes around paths that contain spaces. ViTab uses the first row as the header for ordinary text tables and reads the standard headers of recognized bioinformatics formats.

| Input | What ViTab reads |
| --- | --- |
| Delimited text | TSV, CSV, custom delimiters, and data piped from standard input |
| Spreadsheets | `.xlsx`, `.xlsm`, `.xls`, `.xlsb`, and `.ods` with worksheet selection. Included in the default build |
| Bioinformatics | GFF/GFF3, GTF, VCF, BED, SAM, narrowPeak, broadPeak, and bedGraph |
| Compressed text | `.gz`, `.bgz`, `.zst`, `.bz2`, and single-stream `.xz`, read directly |

### Browse folders and ZIP archives

Open a folder or a ZIP in a terminal and choose a table. Input options such as `-H`, `-d`, `--sheet` and pipeline steps apply to the first table you choose.

```bash
vitab .
vitab "my results/"
vitab results.zip
```

From a table, use `:Ex` (`:Explore`) to return to its folder with the current file selected. Use `:e path` to open a file, directory or ZIP, or press `gf` on a path in a cell. Use `Ctrl+o` and `Ctrl+i` to move back and forward through open tables.

| In the file list | Keys |
| --- | --- |
| Move or jump to the first or last entry | `j` / `k`, arrow keys, `gg` / `G` |
| Open a file, directory or ZIP | Enter, `l` or → |
| Go up and reselect the folder or ZIP you just left | Select `../` at the top and press Enter, or use `h`, ←, Backspace or `-` |
| Filter names in this folder | Type `/` and a query, ↑↓ to select, Enter to open, Esc to clear |
| Toggle hidden entries or refresh the listing | `.` to toggle, F5 or `r` to refresh |
| Close the list | `q` or Esc. Closing the startup list exits ViTab |

In a ZIP, `gf` and `Ctrl+x Ctrl+f` resolve relative paths inside the archive. Only the selected file is unpacked to temporary storage. Edit normally and use `:saveas edited.tsv` to save a copy. Subsequent `:w` updates that copy. The original ZIP is protected even with `:w!`.

Browse subfolders and open unencrypted stored or Deflate entries. Extract nested ZIPs separately. For batch processing and `:cli`, use a standalone table.

### Delimiters and headers

ViTab samples complete records to detect tab, comma, semicolon, or pipe separators in ordinary text. It uses the file suffix when the sample is inconclusive and falls back to tab otherwise. Add `-d` to choose the input separator yourself, using a character or a preset such as `tab`, `comma`, `semicolon`, `pipe`, or `space`. Use `-H` when the first line is data, then refer to columns by number.

```bash
vitab "my results.csv"
printf 'A|12\nB|25\n' | vitab -H -d pipe --filter '$2 >= 20' --no-tui
```

Double quotes protect delimiters inside values by default. Use `--no-quote` for files whose quotation marks are literal characters, or `--quote` to choose a different ASCII quote character. To override automatic detection explicitly, pass `--filetype <auto|sam|tsv|csv>` on the CLI or run `:set filetype=<...>` (`:set ft=<...>`) inside the TUI.

### Excel worksheets

```bash
vitab "$book" --list-sheets
vitab "$book" --sheet 1
```

On a workbook with several sheets, use `--sheet 'Sheet name'` to open one by name or `--pick-sheet` to choose at startup. In ViTab, press `gs` or enter `:sheet` to open the picker. You can also enter `:sheet 2`. Sheet numbers start at 1. Switching sheets starts a fresh view, undo history, and save destination. Export the current view before switching, or use `:sheet! 2` to discard its changes.

The text input limit applies to delimited files and their decompressed contents. Excel loading rejects an explicit finite `--max-bytes` or `VITAB_MAX_BYTES` limit.

### Command output

ViTab can read the space-aligned output of common commands. In `ps aux` output, for example, jump to `%MEM` with `gc` and use `S` to put the largest memory percentages first.

```bash
ps aux | vitab
ls -l | vitab
```

When you pipe ViTab's output to another command, it normally prints the table as plain text. Use `--no-tui` to choose that output explicitly.

### File metadata and column headers

Use `:header` or `:meta` to inspect the opening lines of a file, such as VCF definitions, GFF directives, BED track lines, or leading comments. In that panel, `/` searches, `R` toggles raw lines, `y` copies the current value or raw line, and `Y` copies all raw lines.

Press ↑ from the first record to focus the header. Enter shows column statistics, `s` / `S` sorts, `y` copies the name, and `-` hides the column. Another ↑ reaches file metadata when available. Press ↓ to return to data.

For an ordinary table, press Enter on a data row, the column header, or the metadata banner. Tab cycles through the available roles and back to the content, and Enter applies the selected action. In row detail, Left/Right or `[`/`]` move between records. In column statistics opened from a header, `t` switches between the histogram and frequencies. Esc closes the panel at the previous table position.

If ViTab mistakes a file comment for a header, press Enter → Tab → Enter on the real column names to **Use as header** and keep the comment. If you already deleted the mistaken header with `dd`, the grid shows temporary column numbers such as `$1` and `$2`. Use the same keys on the first data record in source order to make it the header. The deleted text stays out of the file metadata. Press `u` once to undo the promotion and again to undo the deletion.

- **Use as header** makes this row the sole column header. Every earlier source record, including any previous header, becomes file metadata. Later records become data.
- **Use as metadata** moves this record and all earlier records into metadata. Later records are data.
- **Use as data** starts the data section at this record. Earlier records are metadata.

The boundary follows source order. Check the preview before confirming. New metadata can include filtered records and hidden fields. ViTab blocks a change that would bring back removed records. To keep those removals, export the records you want and reopen that file first. Use `u` to undo a completed change.

ViTab stops a role change if it cannot preserve new records or edited cells that would leave the data section. Restore the rows and fields you need and run `:saveas complete.tsv`. If the warning persists, reopen the saved copy before changing roles. Use `:diffself` to review changes against the saved checkpoint or `:diffself opened` to compare with the original table. A header becoming data is reported even when its text stays the same.

In ordinary tables, use `cw` on a header to rename it. Tab and Shift+Tab move between fields. Moving on or pressing Esc before typing keeps the name. Esc after typing applies the edit. On the header, `dd` removes the header. On the metadata banner it removes all metadata. Neither takes a count. To delete one metadata line, press Enter first, then `dd`.

Header `Y`, metadata detail `y` / `Y`, and selections containing only header or metadata copy for external paste. For mixed selections, ViTab pastes only the data with `p`. Pressing `d` or `x` on a line selection (`V`) removes every selected layer in one undoable step. Select only data for substitution, `:mutate`, or Vim selection edits.

## Explore in the terminal

While typing a `:` command, press `Tab` to complete or cycle through the list. At the end of the line, `Ctrl+E` (shown as `^E`) or `→` accepts the inline suggestion. Use `Alt+F` or `Alt+→` for just the next word. If the suggestion comes from command history, Tab also accepts it in full. After choosing a candidate with ↑↓, press Tab or Enter to insert it, then Enter to run.

A red underline marks a command or expression error as you type. The prompt explains the problem. For example, change `=` to `==` in `:filter $score = 10`. You can keep typing an unfinished expression or command prefix. The filter and column pickers also mark errors. In `/` or `?` search, a yellow underline means an invalid regular expression is being matched as literal text.

### Find a value and keep its rows

Use `/` to search forward and `?` to search backward. Starting at the cursor, search wraps through file metadata, visible column headers and data cells. Each matching metadata line, header or cell counts once. Press Enter to confirm a match. Use `n` to continue and `N` to reverse direction. A metadata match shows the original line and its number at the top. Press Enter again to inspect that line. Use `g/` or `g?` to search whole data rows only. Filters always apply to data rows, even when the search also matches a header or comment.

Press Esc or run `:nohlsearch` (`:noh` or `:nohls`) to clear the highlighting. Repeating the search shows it again. Search understands regular expressions and ignores case when the pattern is all lowercase. For an exact search using the current cell, press `*` or `#`. In the search prompt, press Up to choose a scope with Left/Right, then Enter or Down to confirm. From the input, Down opens recent searches. At the end of the input, Tab completes a column value and Right accepts a visible inline suggestion. Whole-row search joins visible fields with tabs, so a regex like `soma.*homo` can span columns. The equivalent filter is `$* ~ /soma.*homo/i`.

A single-field search started in the regular grid keeps its field for `g=`, `g!` and `gF` after renaming, reordering or transposing. Restore a hidden field with `_`. If the field was replaced, search again. A column search started in a transposed view spans fields in one record. To filter by a field, return to the regular grid before searching.

After a search, press `g=` to keep matching rows or `g!` to exclude them. While typing a search, `Ctrl+s` and `Ctrl+x` apply those actions directly. For a cell's exact value, press `=` to keep it or `!` to exclude it. On a numeric cell, `>` and `<` open editable filters starting with `>=` or `<=` at that value.

To filter by a pattern across all visible columns in one command, use `:g/DMAP1/` to keep matching rows or `:v/DMAP1/` to exclude them.

### Choose the columns you need

In a regular grid or its header, press `Shift+Space` to pin through the current column. Repeat at the right edge of the pinned area to clear all pins, or move to another column and repeat to move the boundary. You can also press `g` then Space. Use this sequence if your terminal sends Shift+Space as plain Space, which bookmarks a row. Transpose keeps a separate pin boundary. Counts include the field-name column when present. `:unpin` clears manual pins and leaves those names in view.

`:pin 5` pins the first five visible columns. Then `:unpin 2` releases the two rightmost pins, keeping the first three. With no count, `:pin` pins through the cursor and `:unpin` releases all manual pins. In a transposed table with headers, field names stay visible and Space marks the original record. Use `u` to undo and `Ctrl+r` to redo.

Press `C` to open the column picker with the visible columns selected. To start from scratch, press `Ctrl+u` with an empty search. Type part of a column name, move with ↑ / ↓ and press Tab to add the current column. The query stays highlighted in `[MULTI]` mode and the cursor advances to the next unchecked match. If `date` matches three columns, press Tab three times for all three, or Tab, ↓, Tab for the first and third.

In `[MULTI]`, Space toggles the current match, `Ctrl+z` undoes a pick and Enter applies only checked columns. Type or paste to replace the highlighted query. Press → to edit at the end of the query, where spaces are literal. Esc clears the query and keeps your picks. Use `Ctrl+l` for the checklist.

Use `-` to hide one column. Press `Ctrl+v`, `ll`, `x` to select and hide three. `:cut -3` excludes the third visible column. Use `_` to restore hidden columns. Press `s` / `S` to sort or repeat the key to clear sorting. `:clean` hides columns with only missing values in the visible rows. It keeps constant data columns. Use `u` to undo or `Ctrl+r` to redo.

Press `+` on a column to clear its single-column filters. Conditions shared with other columns remain active. To restore columns hidden with `-`, press `_`, mark the columns with Space, and press Enter. Columns return to their previous positions unless the visible columns were reordered in the meantime. In that case they appear on the right. Both actions can be undone with `u`.

### Count values and open the rows behind a count

In a fresh workbook view, use `gc` to jump to `type`, then press `K`. The frequency table shows six feature types. Search with `/exon`, press Enter to locate that entry, then Enter again to see its **2,811 rows**. Press `q` to return to the refreshed report at the same group when it still exists. If you filter directly with `=` or `!`, `q` only removes that filter. In the frequency table, use Space to select several entries before opening their rows.

On a numeric column, `K` shows its distribution. Tab switches between frequencies and bins when both are available. For counts and coordinate bounds by reference sequence, run `:group seqid start:min,end:max`. Enter on a group opens its rows. Available numeric aggregations are `mean`, `median`, `min`, `max`, and `sum`. These are row counts. To count gene features, first keep only `type == "gene"`.

### Calculate fields and inspect groups

For a table with `sample`, `batch`, `group`, `status`, and `score` columns, the following commands work on the visible records in their current order.

| Task | Command |
| --- | --- |
| Add an independent column | `:addcol grade = if($score >= 90, "A", "B")` |
| Preview an update to an existing column | `:mutate group = upper(trim(value()))` |
| Keep the first row per exact key | `:dedup sample,batch` |
| Count groups and summarize scores | `:group group,status score:mean,score:median` |
| Count combinations or calculate their means | `:crosstab group status` or `:crosstab group status score:mean` |

`:addcol` rejects existing names, including hidden columns. It calculates a snapshot. Like `:dedup`, it fixes earlier filters and sorts in the pipeline. Press `u` to undo the step. For a selection or column header, press `m` and type an expression such as `upper(trim(value()))`. Enter opens a preview of the changed cells. Press Enter again to apply the batch, or Esc to cancel. A calculation error blocks the entire update.

In the bookmarked view (`gm`), new columns also appear in the parent table. If the parent filter hides additional records, ViTab shows how many. Use `:addcol! grade = $score * 2` to include them or press `q` to return. A calculation error leaves the table unchanged. If the parent filters on `$NF`, `$0` or `$*`, or sorts by the last field, appending fields would change the result. ViTab blocks both new calculations and unpacking new keys in `gm`. Press `q` to adjust the parent rules first. Reusing existing unpacked fields is still allowed.

Use `$column` or `$2` for source fields and `value()` for the current target in `:mutate`. Expressions support `+`, `-`, `*`, `/`, `%`, parentheses, quoted text, `if(filter, yes, no)`, `coalesce`, `concat`, `replace`, `trim`, `upper`, `lower`, `len`, `round`, `abs`, `floor`, `ceil`, `log10`, `basename`, `dirname`, `stem`, and `extname`. Arithmetic with missing values produces an empty field.

In a cross-tab or multi-key summary use the arrow keys, then Enter to open the records behind a cell or group. Press `q` to refresh and return, and `q` again to close. Cross-tabs stop above 1,000,000 result cells, counting each metric. Use fewer categories or filter first.

The CLI accepts a single quoted specification for each stage. Use `--group 'group,status score:mean'` for one row per group, or run the example below for a matrix.

```bash
vitab samples.tsv --dedup sample,batch --addcol 'grade = if($score >= 90, "A", "B")' \
  --crosstab 'group grade' --no-tui
```

### Read and compare records

Open a fresh workbook view and enter the command below. Lines beginning with `:` are typed inside ViTab and run with Enter.

```text
:filter $type == "gene"
```

The first two gene rows are **DMAP1** and **NRAS** on reference sequence `NC_000001.11`.

1. Press Enter on the first row. Search the details with `/DMAP1`. Use `j` / `k` to move between fields and `J` / `K` to scroll a long value. Space hides or shows missing fields.
2. Press `q` to return to the grid. On the first row, press `V`, then `j`, then Enter to compare the two rows.
3. Press `d` to show only differences. Press `e` to toggle expanded key/value fields.

For rows that are apart, press Space on each to bookmark it, then enter `:cmp` while two to six marked rows are visible. If you exceed the limit, your selection stays intact. `:mw` exports visible bookmarks. `gm` also shows marks hidden by editable filters, subject to earlier fixed steps and record removals. Use `]m` or `[m` to jump between bookmarks. When you return from a drill-down with `q`, changes to bookmarks follow the records. Bookmarking alone leaves the parent’s save status unchanged. Undoing a record removal restores its bookmark. Keep `seqid` and strand in the comparison when checking GFF coordinates.

### Replace text in visible cells

To remove `chr` from numeric contigs in a BED table, move to the `chrom` column, press `v`, and extend the selection with `j`. Type `:s/^chr\([0-9]\+\)$/\1/gc`. ViTab inserts `'<,'>` when you press `:`. The grid highlights the current match and the bottom prompt shows the replacement. Each `y` immediately updates the displayed value and advances to the next match. Rows stay in place during confirmation. Filters and sorting reapply when you finish. In this example `chr1` becomes `1` within the selection, while `chrX` and other columns keep their values.

| Command | Scope |
| --- | --- |
| `:s/from/to/` | Current data row |
| `:%s/from/to/gc` | All visible data rows |
| `:3,8s/from/to/gc` | Visible rows 3 through 8, inclusive |
| `:.,$s/from/to/gc` | Current row through the last visible data row |
| `:.,.+2s/from/to/gc` | Current row and the next two visible rows |
| `V`, `v`, or `Ctrl+v` followed by `:` | Selected rows, rectangular cells, or columns |

ViTab highlights matching text in the selected scope as you type the pattern and shows the match count or a pattern error. Press `Esc` to return to the original table position. Press Enter to run the command.

With `g`, every match in the scoped cells is eligible. Without `g`, ViTab uses the first match per row. With `c`, press `y` to replace, `n` to skip, `a` to replace all remaining matches, or `l` to replace the current match and stop. `q` or `Esc` stops and keeps accepted changes. `Ctrl+C` discards the session. Press `u` for one-step undo or `Ctrl+r` to redo.

Explicit substitution patterns use Vim syntax for the supported subset. Use `\(...\)` for capture, `\|` for alternatives, `\+` for one or more, and `\V` for literal text. Use `\1` in the replacement for the first group and `&` for the whole match. `i` ignores case and `I` matches case. An empty replacement deletes the matched text. Choose another delimiter for paths, as in `:%s#/old/run/#/new/run/#gc`. Add `\v` for the supported very-magic forms, such as `:s/\v^chr([0-9]+)$/\1/gc`.

Search with `/pattern`, then use `:%s//new/gn` to count matches, cells, and rows. Change `n` to `c` to confirm each match. An empty pattern reuses the last cell search or substitution pattern, including its matching rules. The range of the substitution determines which cells it visits.

Substitution follows the visible editable fields. Source fields and unpacked snapshots match independently. Hidden rows and columns and headers are excluded. Use `:w cleaned.tsv` to export. If changes were omitted the quit guard stays active. Use `:clear` and `_` to restore rows and columns, then export a complete TSV or CSV.

### Edit and paste cells

In either pane, `i` edits at the end, `I` at the start, `a` appends, `cw` replaces and `dw` clears. **Esc keeps your input and exits editing.** Enter applies the row and moves down. Shift+Enter applies it and moves up in the same column. Use `Ctrl+k` if your terminal sends the same key for both. Undo with `u`, redo with `Ctrl+r` and export with `:w`.

Tab accepts a suggestion, then Tab moves right. Shift+Tab moves left. Esc dismisses a suggestion first. Enter applies only the text you typed or accepted. Browse values with `Ctrl+n/p`, take a character from above or below with `Ctrl+y/e`, or complete a path with `Ctrl+x Ctrl+f`. Press `Ctrl+v` then Tab or Enter to insert a literal tab or newline.

When the status bar shows `COL HEADER`, press Down to move into the first data row. When it shows `FILE META`, press Esc to return directly to the data. Edit and paste apply to visible data cells.

In TSV, CSV or an Excel sheet, `o` / `O` immediately displays a draft row marked `+` below or above the cursor. Existing records move down to make room. Tab across fields. `Ctrl+g` or F3 switches to a vertical form. Undo restores a whole record. Filters and sorting apply on commit. Esc drops an untouched new row and Enter inserts a blank row. From Row Detail use `i`, `cw` or `o` to open the form. Press `i` on a selected rectangle to enter a series of records.

**Adding rows from a VCF.** Run `:saveas view.tsv` then press `o` or `O`. ViTab verifies and opens the exported copy at the corresponding position. Use `:w` to save that copy and `Ctrl+o` to return to the VCF. After `:w view.tsv` you can also press `o`, then use `:w!` to update the opened copy. Export a fresh view if the data, projection or file has changed.

ViTab reopens a copy with its actual separator, even when the filename suggests another one. For a separator other than Tab or comma, use `:saveas -t fresh.tsv` before adding a row.

Copy cells with `yw`, rows with `yy`, columns with `YY`. `4yw` includes empty fields. `p` overwrites cells from the cursor. For whole rows, `p` / `P` insert below or above, `yyp` duplicates a record, and `V` then `p` overwrites a selected row. Across panes, whole rows match unique column names and fall back to visible order when no names match.

Pasting TSV into the grid can expand ordinary tables. Pasting inside a field keeps the entire text in that field. Review changes with `:diffself` or use `:diffself opened` for the initial values. `]c` / `[c` navigate, Enter expands a change, `do` restores a mapped value and `q` returns. In a two-file comparison `do` takes the opposite value and `dp` sends the current value. Undo in the receiving pane.

### Edit the table in Vim

On a complete table in source order, `:vi --cell` starts Vim in Insert mode at the current cell. `:vi --insert` adds rows in ordinary TSV and CSV. For filtered, reordered or extended views use F2 or `o` to preserve the mapping to the original table.

Use `:vi --cell` on editable fields in native formats. Original headers and metadata in native formats are read-only.

For an edit to one or more cells, start with [search and replace](#replace-text-in-visible-cells). Use Vim when you need to edit several values directly or reshape a block of cells.

F2, `:vi` or `:vim` edits the current data. On a projected view keep the `_vitab_row` IDs, column labels and order intact so hidden data can be preserved. `:vim --all` edits the full table in source order. **`:vim --view` replaces the active table with the visible result.** Use `:vi +12` to start on physical line 12.

To edit a region, select cells, rows, or columns in the normal orientation and press F2, or run `:'<,'>vim`. You can also use a row range such as `:2,5vim`. ViTab opens the selected data cells and writes the saved values at their captured positions. A larger result inserts the needed rows below the selection and columns to its right, shifting the surrounding data. A smaller result leaves empty cells inside the old selection.

Press F2 in Vim's table buffer to save and return to ViTab, or use `:wq`. Use `:q!` before saving to discard the edit. ViTab records the last saved result as one undo step. An unchanged buffer creates no step. Use `u` to recover the previous data and view, or `Ctrl+r` to redo the import. A rejected import leaves the temporary file available at the location shown in ViTab.

F2 and `:vi` work on ordinary TSV and CSV with standard double quoting and use the `vim` executable on your PATH. After saving in Vim, return to ViTab and use `:w result.tsv` to write the file.

ViTab starts Vim without your vimrc or plugins and disables modelines. In a mixed selection keep the row IDs, column layout and read-only values unchanged. Changing a protected value rejects the whole import and keeps the draft. A selection containing only read-only fields stays in ViTab.

## Write filters

Press `F` to open the filter editor. With an empty rule, start typing right away. If rules are already present, use `i` to edit the selected rule or `o` to add one below it. Press `Ctrl+s` to apply. You can also write a rule directly in the command bar.

Press Space in the filter editor’s normal mode to disable or enable a rule. Disabled rules follow the original fields through renames and reordering where possible. A `[!]` means the target is uncertain. Restore the original columns or order, or press `S` to replace the whole rule. Return to normal mode with Esc and press Space to enable the replacement.

```text
:filter $type == "gene" && $strand == "+"
```

Use Tab to complete the current input or the arrow keys to select a suggestion. An Enter that inserts a candidate leaves you in the command bar. Press Enter once the command is ready. `Ctrl+w` deletes the preceding word or punctuation group in text inputs. `Alt+Backspace` does the same when your terminal sends that shortcut. At the `:` prompt, `Ctrl+r` searches command history.

Type a space after `:w`, `:saveas`, or `:diffsplit` to see paths relative to the working directory. Tab completes a filename or enters a directory. Shift+Tab cycles backward. If `output.txt` exists, press Tab just after `ou` in `:w ou.txt` to get `:w output.txt`. For a new file, try `:w new.tx` followed by Tab to get `:w new.txt`. Press Right to accept a dim suggestion.

Try `:vertical diffsplit "other table.tsv" --key id`. Tab after `--key ` suggests base columns. After `--columns `, choose `name` or `position`. In a command, search, or difference inspector, F1 shows related keys. Press F1 or Esc to return. Use `Ctrl+r` to look up a previous command while editing its arguments.

In a filter, Tab can fill the file and column in an `@file:$column` reference. Use `#` to pick a worksheet in a workbook reference. Search offers literal table values. Replacement offers suggestions for the pattern, replacement text, and flags at the cursor.

| To express | Example |
| --- | --- |
| Named column or a name with spaces | `$type` or `${Read count}` |
| First or last visible column | `$1` or `$NF` |
| Equality or numeric comparison | `$type == "gene"`, `$start >= 100`, or `$end > $start` |
| Substring or regex | `$attributes contains "DMAP1"` or `$type ~ /^gene$/i` |
| Any visible cell in the row | `$0 contains "DMAP1"` |
| Missing value | `is_na($score)` |
| Exact key/value pair | `has_kv($attributes, "gene", "DMAP1")` |
| Combined conditions | `&&`, `\|\|`, and `!` for AND, OR, and negation. Use parentheses to group conditions |

Use double quotes for literal text and unquoted numbers for numeric comparisons. In a shell, put single quotes around the entire expression so `$` reaches ViTab. A dot represents a missing value in native bioinformatics tables. For an ordinary text table, `is_na` also recognizes common markers such as empty values, `NA`, and `NaN`.

Ordered comparisons and numeric sorting preserve integer-equivalent values in the signed 128-bit range. Other finite numbers use double precision.

Press `q` in the grid to remove the latest filter or drill-down layer. `:clear` removes editable rules together. Earlier work can be fixed in the pipeline after an operation such as `:unpack`. Use `u` to undo that operation if you want to change an earlier step.

### Match a list from another file

Use `in` or `==` for exact membership, `not in` or `!=` for exact exclusion, and `contains` or `not contains` for partial matches.

TSV/CSV lists preserve spaces in the decoded field values. Plain-text lists trim surrounding whitespace.

| List column | Reference |
| --- | --- |
| First or last column of a text list | `@examples/genelist.txt:$1` or `@examples/genelist.txt:$NF` |
| Named column | `@panel.tsv:$gene` or `@panel.tsv:${Gene Name}` |
| Column in a workbook | `@panel.xlsx#2:$gene` or `@panel.xlsx#"Panel A":$gene` |
| Path with spaces | `@"lists/my panel.tsv":$gene` |

Keep the `$` after the colon. While entering a rule, type `@` to browse paths, `#` to choose a sheet in a supported workbook, and `:` to see its columns. For the current column, `:in @examples/genelist.txt:$1` is a shortcut. Use `:notin` to exclude those values.

## Extract columns

Use `:unpack +attributes:*` to discover all keys in the visible records and keep the original column, or use the equivalent `:unpack +attributes`. Quote `--unpack '+attributes:*'` in the shell. Extracted values are independent snapshots. Press `gd` to inspect a source or definition. To extract two specific keys, run the following command.

```text
:unpack +attributes:gene,gene_biotype
```

The `+` keeps `attributes` in the view. Omit it to replace the source with the extracted columns. Running the same extraction again reuses existing columns and makes any hidden ones visible. The picker and row details show the source of the new columns. If another column already has the same name, ViTab distinguishes them with names such as `gene@attributes`. In a filter, refer to it as `${gene@attributes}`.

ViTab recognizes common key/value layouts. For a column that uses commas between pairs and colons between keys and values, pass `-s ',:'` for this extraction. The first character separates pairs and the second separates a key from its value.

```bash
printf 'gene\trefs\nDMAP1\tGeneID:55929,HGNC:18291\n' |
  vitab -d tab --unpack -s ',:' +refs:GeneID --cut gene,GeneID --no-tui
```

If a key is misspelled, the error may suggest a spelling from the source column. If a key exists only outside the current filtered rows, ViTab reports zero matches for that key in the view.

## BED and VCF

### BED gene intervals

The [BED6 example](examples/GRCh38.p14_genes.example.bed) contains six gene intervals from the [bundled GRCh38.p14 GFF](examples/GRCh38.p14_genomic.gff.example.gz). Names are from the GFF `Name` field, and the scores are set to zero. The BED start is the GFF start minus 1. The end coordinate stays the same. BED uses a **zero-based start and exclusive end**. GFF coordinates are 1-based and inclusive. [UCSC BED format](https://genome.ucsc.edu/FAQ/FAQformat.html#format1)

ViTab supplies the standard column names for a headerless BED file. This example finds the three genes on reference sequence `NC_000001.11` and sorts them by start.

```bash
bed=examples/GRCh38.p14_genes.example.bed
vitab "$bed" \
  --filter '$chrom == "NC_000001.11"' \
  --cut name,chromStart,chromEnd,strand --sort chromStart:n --no-tui
```

To find gene intervals overlapping `[114700000, 114710000)` on that sequence, compare both endpoints. The result contains **NRAS**. The last command below uses the BED `name` column as a list and matches all six genes in the workbook.

```bash
mkdir -p vitab-output
vitab "$bed" \
  --filter '$chrom == "NC_000001.11" && $chromStart < 114710000 && $chromEnd > 114700000' \
  --cut chrom,chromStart,chromEnd,name,strand -o vitab-output/overlaps.tsv

vitab "$book" --filter '$type == "gene"' --unpack attributes:gene \
  --filter '$gene in @examples/GRCh38.p14_genes.example.bed:$name' \
  --cut gene,seqid,start,end --no-tui
```

### Working with BED intervals

| Command | Result |
| --- | --- |
| `:bed len` or `:bed length` | Append `length_bp` |
| `:bed stats` | Show record count, sum of row lengths, covered bases, and zero-length count |
| `:bed check --genome hg38.fa.fai` | Validate coordinates and sequence bounds. Also accepts `chrom.sizes`. |
| `:bed merge` | Merge overlapping or adjacent BED3–6 intervals into BED3 |
| `:bed extend 100 --genome hg38.fa.fai` | Extend both ends of BED3–6 intervals by 100 bp |
| `:bed write result.bed` | Export selected records as native BED |

Commands use the currently visible rows. `:.bed extend 100` works on the cursor row and opens the result. Without `--genome`, starts are clamped to zero and the status line reports that chromosome ends were unchecked. Use `u` to undo and `Ctrl+r` to redo. Length and coverage use the outer span for BED12. Use `:w result.tsv` for the current table view with headers and derived columns.

Save edits that would be left out before running `:bed merge` or `:bed extend`. For the resulting table, use `:saveas new.tsv` to choose a separate destination. Undo returns to the earlier table.

### SAM alignment records

Open `vitab sample.sam`, or pipe SAM from `samtools view`. High-confidence headerless SAM pipes are detected automatically, or pass `--filetype sam` for deterministic scripts (note: `samtools view -h` includes SAM headers, while ViTab's `-H` treats the first row of plain delimited text as data).

```bash
samtools view sample.bam chr1:100000-110000 | vitab --tui
samtools view -h sample.bam chr1:100000-110000 | vitab --tui
samtools view sample.bam | vitab --filetype sam --cut QNAME,FLAG,MAPQ --no-tui
```

Use `:set ft?` to inspect the detected filetype and source, or `:set ft=sam` / `:set ft=tsv` / `:set ft=csv` / `:set ft=auto` to reparse the original input in place (undoable with `u` / `Ctrl+r`).

Use `:header` to inspect the SAM header. Focusing a `FLAG` cell shows a live bit summary in the bottom bar; press `Enter` to expand every set bit and derived predicate in Row Detail (`[` / `]` cycles visible records while keeping focus on `FLAG`). Use `:sam flag mapped primary !duplicate` to keep mapped primary records without the duplicate flag. Use `:sam stats` to count the visible records, with MAPQ 255 counted separately as unavailable. Use `:unpack +tags:NM,RG,AS` to expand optional fields.

`:sam write subset.sam` preserves the SAM header and the original fields and order of selected records. Use `:w review.tsv` for the current table view with expanded tags.

### VCF variant records

The [synthetic VCF](examples/synthetic-variants.example.vcf) has six fictional variant records and two example samples. Open it with `vitab "$vcf"` after setting the variable below. ViTab displays `#CHROM` as `CHROM`. Use `:header` to read the file's field definitions. Row Detail shows descriptions from the VCF header for fields such as `INFO` keys and `FILTER` values when available.

Keep `PASS` records, extract depth (`DP`) and alternate allele frequency (`AF`) from `INFO`, then apply thresholds. The result contains **demo1:105** and **demo2:115**.

```bash
vcf=examples/synthetic-variants.example.vcf
vitab "$vcf" \
  --filter '$FILTER == "PASS"' --unpack +INFO:DP,AF \
  --filter '$DP >= 30 && $AF >= 0.10' \
  --cut CHROM,POS,REF,ALT,DP,AF --sort CHROM,POS:n --no-tui
```

Extract genotype `GT` from sample `DEMO_A`, find records carrying the bare `DB` flag, or inspect the record with missing quality. ViTab uses the row's `FORMAT` field to interpret sample values.

```bash
vitab "$vcf" --unpack +DEMO_A:GT --cut CHROM,POS,DEMO_A,GT --no-tui
vitab "$vcf" --filter 'has_kv($INFO, "DB", "true")' --cut CHROM,POS,ID --no-tui
vitab "$vcf" --filter 'is_na($QUAL)' --cut CHROM,POS,QUAL,DEMO_A,DEMO_B --no-tui
```

### Filter and export VCF directly

Use `:vcf filter` to open a preview, or enter a rule after the command. Press Enter in the preview to apply it. The following rule keeps a record when a single sample simultaneously has a called alternate genotype, depth of at least 10, and genotype quality of at least 20.

```text
:vcf filter FILTER == "PASS" && any_sample(FMT/GT == "alt" && FMT/DP >= 10 && FMT/GQ >= 20)
```

Use `sample("DEMO_A", FMT/GT == "alt")` for a named sample. Read site annotations directly as `INFO/DP` and use an explicit zero-based index or `[*]` for array tags such as `INFO/AF`. Combined allele-array conditions use a shared explicit index. Missing numeric values fail comparisons, including negated comparisons. Use `is_na(INFO/DP)` to select them. A missing or partly missing genotype matches `FMT/GT == "missing"` inside a sample condition.

The command line accepts the same expressions, including in replay commands from `:cli`.

```bash
vitab "$vcf" --vcf-filter 'FILTER == "PASS" && INFO/DP >= 30 && INFO/AF[*] >= 0.10' \
  --cut CHROM,POS,ID --no-tui
```

`:vcf write subset.vcf` exports the selected native records with validated native field edits, complete headers and all samples. Export visible snapshots separately with `:w review.tsv`.

## Compare two files

Run `vitdiff` to compare two files. With the two CSVs from the [quick start](#search-edit-and-save-a-small-table), this comparison matches orders by ID and shows the changed status on order `A01`.

```bash
vitdiff --key id vitab-output/orders.csv vitab-output/orders-reviewed.csv
```

If your installation only provides `vitab`, replace `vitdiff` with `vitab --diff`. To enable the short command with a default Cargo install, run `ln -s vitab ~/.cargo/bin/vitdiff` once. Existing `vitabdiff` links still work.

The shell command opens side-by-side panes by default. Add `-o` for stacked panes. Use `--key id` to match records by a unique column and repeat `--key` for a composite key. From within ViTab, open a second table with `:diffsplit other.tsv` for stacked panes or `:vertical diffsplit other.tsv` for side-by-side panes.

In the active pane, the current row and column are teal over unchanged cells and purple over differences. The intersection has a stronger background. Row markers and underlined values still identify changes. Monochrome mode uses reverse video for the current cell.

| Task | Keys or command |
| --- | --- |
| Find a change | `]c` / `[c` jump to the next or previous difference. `:diffonly` shows only differences in the current split. Use ↑ / ↓ to select a record and ← / → or `h` / `l` to select a changed field. Enter returns to the full comparison at that cell. Esc or another `:diffonly` restores the full comparison. |
| Inspect a changed record | Press Enter on a changed row to open **Row differences** at the first changed field. Use `Ctrl+f` / `Ctrl+b` to page, `Ctrl+d` / `Ctrl+u` for half pages, and Enter on a field to read its full values. Use `:diffdetail` to inspect the current paired row. |
| Inspect columns or file metadata | `:diffcolumns` compares column mappings and headers. `:diffmeta` compares file metadata. Press `g` then Enter to open regular row details, including header and metadata controls. |
| Switch panes or orientation | Press `Ctrl+w`, then `w` to switch, `H` for side by side, or `K` for stacked. |

`:diffonly` keeps each pane’s original row numbers and hides identical rows and columns. If a column changes in only some rows, matching cells are blank so the fields stay aligned. `""` marks an actual empty string and `∅` a missing column. A placeholder fills the opposite pane for a one-sided record. Use `Ctrl+f` / `Ctrl+b` to page. This display leaves filters, column order and export scope intact.

Changed cells carry the strongest highlight. Changed rows and column headings provide context, and a divider separates the panes. You can hide a column with `-`, remove a record with `dd`, and undo with `u` in the active pane. Moving to a column also brings its peer into view. When the orders can align, blank placeholders keep unmatched rows or columns lined up with the other pane. Row wrapping, pinned columns, or transposing can limit this alignment.

On a path, press `gf` to open the file. Use `Ctrl+o` to return and `Ctrl+i` to go forward. `gd` follows a field to its definition or source. With multiple files open via `gf`, `:q` closes the current file first. `:wq` saves it and closes it. `:q!` or `ZQ` discards its edits. Use `Ctrl+w` then `q` or `c` to close a clean pane. `:qa` checks all open tables before exiting. `:qa!` discards all changes and exits.

Shell-launched comparisons keep six context rows on each side of a change and fold longer unchanged spans into a counted line. Press `zo` on that line to open it. To close it again, move to a row inside the opened span and press `zc`. Use `za` to toggle the current fold and `zi` to turn folding for the comparison off or back on. `gg` moves to the top with folds intact. Export still uses the full current table view.

In aligned panes, `j` and `k` scroll from the edge of the visible grid, counting a fold as one screen row. Each pane has its own jump history. After a search, row address, or difference jump, use Ctrl+o to go back and Ctrl+i (or Tab in Normal mode) to go forward.

With redirected output or `--no-tui`, `vitdiff` writes JSON Lines and exits with 0 for equal tables, 1 for differences, or 2 for an error.

TSV and CSV fields are compared as text, so `2026/12/16` and `2026-12-16` differ. By default, ViTab aligns identical rows first, then pairs similar records in source order within each changed block. Fields have equal weight and pairs of empty fields contribute nothing. Similarity only affects alignment. Press Enter to see the original text of each changed field.

Where similarity is too low or the block is too large, ViTab pairs the remaining rows in order and marks surplus rows as additions or removals. With `--columns name`, `?` marks unpaired records if no fields correspond. If records have moved, use `--key` with a unique identifier.

By default, comparison aligns records by their decoded contents and compares fields in physical column order. The header participates as a record. Blank or repeated names are supported, and moving columns changes their values at those positions. To correct a header, press `g` then Enter on the intended record, and use Tab to select the header role. Use `--columns name` to prefer unique column names. Run `:diffmeta` to inspect file metadata differences. Metadata-only differences emit `metadata` records in JSON Lines and return exit code 1.

### Try the changes-only view

Run these commands to create two sample order tables. They replace any existing examples with the same names.

```bash
mkdir -p vitab-output
printf 'id\tdate\tstatus\titem\nA01\t2026/12/16\topen\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\topen\tBook\n' > vitab-output/before.tsv
printf 'id\tdate\tstatus\titem\nA01\t2026-12-16\tdone\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\tready\tBook\n' > vitab-output/after.tsv
vitab --diff --key id vitab-output/before.tsv vitab-output/after.tsv
```

Type `:diffonly`. Both panes should show just rows 1 and 3 and the `date` and `status` columns. Row 1 shows changes to the date separator and status. Row 3 shows only the status change. Press `j` and Enter to return to the status cell in row 3 of the full comparison. Use `Ctrl+w` then `K` to stack the panes. Type `:qa` to quit. [Watch the recording](examples/demos/README.md)

## Remove rows or columns and repeat an edit

Press `dd` to remove a record or `3dd` for three. Select rows with `V`, columns with `Ctrl+v`, or a rectangle with `v`. Press `d` or `x` to remove rows, hide columns or clear the rectangle immediately. Paste a cleared block with `p`. `u` undoes one action. Press `c` to fill a selection or `Ctrl+y/e` to fill a rectangle from above or below.

Press `.` to repeat an edit. Type `cwPASS`, Esc, then `j.` to set the next value to PASS. Searching, filtering and sorting keep your last edit. Once you start another edit, `.` will not repeat an earlier deletion, even if the new edit is refused or cancelled. Pressing Esc to discard an unsubmitted `:` command keeps the previous edit available. A successful count such as `:s/A/B/n` also keeps it. Submitting a substitution on a visual selection clears it, even with `n`.

Each comparison pane remembers its own repeatable edit. A `do` or `dp` request clears the repeat in the active pane. The other pane loses its repeat only when its value changes. Use `-` to hide a column and `_` to restore it.

## Export

When saving the full, non-transposed view of an ordinary text table with `:w` or `:saveas`, ViTab writes the file metadata above the table header and data in TSV, CSV, and their gzip variants. Metadata that could otherwise be read as a table row gets a comment prefix. Row ranges and bookmarked rows omit file comments. To include comments, extend a Visual selection up to the metadata banner and export to TSV or CSV. When a format omits selected comments, the export message says so. Selecting only the header and running `:tomd` copies the Markdown header and separator.

An export uses the current rows and columns in their displayed order. Use a new destination when you want to keep the source and earlier results. Run `mkdir -p vitab-output` in your shell first. The following commands run inside ViTab.

For a new destination, `.csv` and `.tsv` select the output separator, including before `.gz`. Other text names use the input separator. Writing back to the original file keeps its input separator. Use `:w -t view.txt` for tabs or `:w -d ';' view.csv` for semicolons. `:w -d '\t' view.txt` also writes tabs. A destination set by `:saveas` remembers its separator for subsequent saves.

| Task | Command |
| --- | --- |
| Write the view as TSV, CSV, or gzip-compressed text | `:w vitab-output/view.tsv`, `:w vitab-output/view.csv`, or `:w vitab-output/view.tsv.gz` |
| Write visible rows 1 to 5 | `:1,5w vitab-output/first-five.tsv` |
| Write bookmarked rows that are still visible | `:mw vitab-output/bookmarks.tsv` |
| Copy as Markdown and optionally save a file | `:tomd` or `:tomd vitab-output/view.md` |
| Write a data-only Excel sheet | `:w! vitab-output/view.xlsx` |
| Save with a default destination for later writes | `:saveas vitab-output/view.tsv`, then `:w` or `:wq` |

Press `V` to select rows or `Ctrl+v` to select columns. Use `:'<,'>w` with a destination to write the selection. The range identifies the selection when you use `:` from Visual mode. Use `y` or `Y` to copy a selection, with `Y` including column headers when available. When the clipboard is unavailable, save the view to a file. `p` and `P` use the last grid copy. Copying text from a detail, comparison or summary, or with `:cli` or `:tomd`, clears that grid copy in both panes.

Plain `:w` protects existing files, though it can update a destination established with `:saveas`. Use `:w!` for an intentional replacement. An Excel export creates one worksheet of values, omitting formulas, styles, and other sheets. ViTab protects the original workbook even with `!`, so choose a different filename. It also protects native bioinformatics inputs from in-place export. Use TSV for a table view. Use `:bed write` and `:sam write` for native BED and SAM output.

In a regular table, press `Ctrl+v`, then `ll` to select three columns. Type `:saveas dates.tsv` to save just those columns. You can quit with `:q` if the selection covers all visible rows, all edits and any file metadata. Extend the selection up to the metadata banner to include file comments. A later `:w` without a range writes the entire visible view.

Use `ZZ` to close the current table.

- With unsaved changes, `ZZ` saves to the default file set by `:saveas` before closing. With no default file, ViTab keeps the changes open.
- With no changes to save, `ZZ` closes without writing. If you set a default file and ViTab cannot confirm the last save went there or the file is missing, the table stays open. Use `:q` to close or `:saveas new.tsv` to save another copy.

A filtered view, hidden columns or a row range can overwrite a complete copy with a subset. ViTab stops before writing in this case, even with `:wq!`, `:x` or `ZZ`. Write the subset to a new path with `:w subset.tsv`. To intentionally replace a writable copy, run `:w! path.tsv` separately and check the result before quitting. Sorting, reordering all columns and explicitly deleting rows with `dd` still allow a complete save.

When comparing two views of the same source, save to a separate path. If you use a symbolic link to an open or saved file, its gzip suffix must agree with the saved filename.

If filters or column choices hide edits, `:w new.tsv` exports the chosen view and reports what remains unsaved. `:wq` stops before writing. Use `:clear` to remove filters and `_` to restore columns, then save the complete TSV or CSV. To keep only the exported subset, check the file and use `:q!` to discard the other changes.

After changing row roles, include the new header fields and any records moved into the data section when saving. Use ordinary TSV, CSV or their gzip versions to preserve metadata and headerless tables. Reopen a headerless file with `-H`. If an Excel, Markdown or transposed export would omit edits, you can still export a new copy with `:w` or `:saveas` using the required format options. The edits remain unsaved, and even `:wq!` stops before writing.

Batch exports use `-o`, which can replace an existing destination. A `.md` or `.markdown` path selects Markdown by extension and `.xlsx` writes a data-only workbook.

```bash
mkdir -p vitab-output
vitab "$book" --head 5 -o vitab-output/preview.md
vitab "$book" --filter '$type == "gene"' --unpack attributes:gene,gene_biotype \
  --cut gene,seqid,start,end,strand,gene_biotype -o vitab-output/gene-features.xlsx
```

## Run a repeatable pipeline

ViTab applies operations in the order you write them. If a filter uses a column number such as `$2`, run it before a `--cut` that would change that position. This example matches the [bundled gene list](examples/genelist.txt) after extracting the name from `attributes`. It writes a Markdown table containing **RET**.

```bash
vitab "$book" --sheet 1 \
  --filter '$type == "gene"' \
  --unpack attributes:gene,gene_biotype,description \
  --filter '$gene in @examples/genelist.txt:$1' \
  --cut gene,seqid,start,end,strand,gene_biotype,description \
  --sort seqid,start:n --pretty --style markdown
```

In the grid, use `:cli` to copy a shell command for the current view when its operations can be replayed on the command line. Read it before running it. When the original input was a pipe, supply that input again.

Views that depend on an external `@file` list use a frozen copy of that list. Use `:w` to export those views as a snapshot.

| Option | Use |
| --- | --- |
| `--filter EXPR` or `-F EXPR` | Keep matching rows. Repeat to narrow the result |
| `--cut SPEC` | Select or reorder by name, index, or range, such as `2,1,4-6`. Add `--complement` or `-v` to exclude columns |
| `--sort SPEC` | Sort by one or more columns. `:n` is numeric, `:r` reverses order, and `:nr` is numeric descending |
| `--unpack [-s PK] SPEC` | Extract keys from a field. Use `+col:key1,key2` to keep the source |
| `--clean` | Hide columns whose values are all missing at this step. The report goes to stderr and the data to stdout |
| `--head N`, `--tail N`, `-T` | Keep the first or last rows, or transpose |
| `-d`, `-D`, `-H` | Set the input delimiter, output delimiter, or headerless input |
| `--no-tui`, `--tui`, `-o FILE` | Write plain output, request interactive mode, or export and exit. `-o -` sends output to stdout |
| `--pretty`, `--style` | Render a table as `rounded`, `plain`, `ascii`, or `markdown` |
| `--theme`, `--sheet`, `--pick-sheet`, `--list-sheets` | Choose the colors or a workbook sheet |
| `--help`, `--version`, `--completions SHELL` | Show options, print version and build information, or generate shell completions |

For a small preview, use `vitab "$book" --cut seqid,type,start --head 5 --no-tui`. To preview which columns survive cleanup, try this short example. The output keeps `constant` and the cleanup report names `empty`.

```bash
printf 'gene\tempty\tconstant\nDMAP1\tNA\tOK\nNRAS\t\tOK\n' |
  vitab -d tab --clean --no-tui
```

## Key reference

The keys below apply in the main grid. A panel can assign a different action to the same key, so use the hints at the bottom of that panel.

| Task | Keys |
| --- | --- |
| Move and jump | Arrow keys or `h/j/k/l`, `gg` / `G` for first or last row, `:25` for visible row 25, `0` / `$` for first or last column, `gc` to find a column |
| Jump history | Ctrl+o goes back. Ctrl+i or Tab in Normal mode goes forward |
| Scroll | `Ctrl+d` / `Ctrl+u` for a half page, `Ctrl+f` / `Ctrl+b` for a page, `zz` to center the current row |
| Search and filter | `/` or `g/` to search, `n` / `N` for matches, `=` / `!` to keep or exclude a cell value, `F` to edit rules |
| Edit and paste | `cw` replace, `i` edit, `o` insert a row, `p` paste, F2 open Vim |
| Edit or change the view | `dw` clear cell, `dd` remove row, `-` hide column, `.` repeat, `u` / `Ctrl+r` undo or redo, `C` select columns, `s` / `S` sort |
| Inspect and summarize | Enter for row detail, `K` for column statistics, `V` then Enter on two to six selected rows to compare |
| Select and copy | `v` / `V` / `Ctrl+v` select blocks, rows or columns. `yw` / `yy` / `YY` copy cells, rows or columns. `Y` includes headers on a selection |
| Navigate and review | `gf` open a path relative to the source file, `gd` go to definition, `gm` open bookmarks, `gr` / F5 refresh, `:diffself` review changes |
| Read a wide table | `Shift+Space` or `g` then Space toggles pins, `:pin [N]` pins columns, `:unpin [N]` releases them, `:set wrap` wraps long cells, `:set colwidth=40` adjusts width, `:transpose` swaps rows and columns |
| Adjust display | `:set theme=light` or `:set theme=dark`, `:set nonumber` to hide row numbers, `:set nobar` to hide inline bars, or `:set nosemantic` to turn off semantic colors |
| Get help or leave | F1 or `:help` for searchable keys and commands, `q` to close a panel or remove a layer, `:q` to quit a saved view, `:q!` or `ZQ` to discard changes |

Row Detail formats JSON objects and arrays for reading and copies the original value. Use `h` / `l` to pan across a long field and `w` to return to wrapping.

While typing a search, use `Alt+r` to switch between regex and literal text, or `Alt+c` to cycle case matching. `Esc` restores your starting cell. `Ctrl+C` cancels the current mode. Press it twice in Normal mode to discard view changes and quit. An export of the full visible view clears the quit protection. An export of selected rows or columns leaves the rest of the view protected.

To enable Zsh completions, add this to your shell configuration. In Bash, replace `zsh` with `bash`.

```bash
eval "$(vitab --completions zsh)"
```

For Fish, add the following.

```fish
vitab --completions fish | source
```

Completions can suggest columns and keys for supported text files and for small Excel workbooks up to 4 MB. Use the in-app pickers for larger workbooks.

## Troubleshooting

| What you see | What to do |
| --- | --- |
| `vitab: command not found` | Install from the checkout and put Cargo's executable directory on your `PATH`, or run `./target/release/vitab` after a release build |
| A new build still behaves like the old one | Use `command -v vitab` to check the path. Compare the build time and Git revision in `vitab --version` and `./target/release/vitab --version` |
| Everything is in one column | Set the input delimiter with `-d comma`, `-d tab`, or another suitable preset |
| The first line became a header | Reopen an ordinary text table with `-H` and refer to columns as `$1`, `$2`, and so on |
| A column name is rejected | Confirm its spelling with `gc` or Tab. Use `${Column Name}` for headers that contain spaces or punctuation |
| Search jumps but the row count stays the same | Press `g=` to turn the last search into a filter |
| `q` leaves ViTab open | It closes the active panel or removes a filter or drill-down. Use `:q` to exit |
| `:clear` leaves earlier steps in effect | Use `u` to reach the earlier view, or reopen the source and apply the steps again |
| The export already exists | Pick a different destination, or use `:w!` / `:tomd!` to replace it intentionally |
| The copied data is missing | Check the clipboard status message. Some remote terminals handle copy requests through the terminal. File export works in either case |

ViTab is distributed under the [MIT License](LICENSE).

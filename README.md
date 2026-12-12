# ViTab

[简体中文](README.zh-CN.md) · [Watch the offline demos](examples/demos/README.md)

ViTab is a terminal tool for reading, searching, and editing tabular data. Open a CSV, TSV, or spreadsheet, find the records you need, and save an edited copy. Compare two files with `vitdiff` or repeat a workflow from the command line.

[Quick start](#quick-start) · [Open files](#open-files) · [Work in the grid](#explore-in-the-terminal) · [Write filters](#write-filters) · [Extract columns](#extract-columns) · [BED and VCF](#bed-and-vcf) · [Compare two files](#compare-two-files) · [Export](#export) · [Command line](#run-a-repeatable-pipeline) · [Key reference](#key-reference) · [Troubleshooting](#troubleshooting)

## Quick start

### Install with Homebrew

On macOS, install both `vitab` and `vitdiff` with one command.

```bash
brew install activationenergy/tap/vitab
```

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

The four offline demos show how to pick columns and filter, read and compare rows, drill into a frequency count, and extract fields for a list match. Each recording has step markers and captions. [Open the demo guide](examples/demos/README.md)

The `[RO]` indicator means the workbook is open read-only. Export a table view to a new TSV, CSV, or data-only XLSX file when you want to save results. [Export options](#export)

The workbook uses public GRCh38.p14 reference annotations. You can also open the same records directly from the [compressed GFF](examples/GRCh38.p14_genomic.gff.example.gz). [NCBI GRCh38.p14](https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14)

## Open files

Use quotes around paths that contain spaces. ViTab uses the first row as the header for ordinary text tables and reads the standard headers of recognized bioinformatics formats.

| Input | What ViTab reads |
| --- | --- |
| Delimited text | TSV, CSV, custom delimiters, and data piped from standard input |
| Spreadsheets | `.xlsx`, `.xlsm`, `.xls`, `.xlsb`, and `.ods` with worksheet selection. Included in the default build |
| Bioinformatics | GFF/GFF3, GTF, VCF, BED, SAM, narrowPeak, broadPeak, and bedGraph |
| Compressed text | `.gz`, `.bgz`, `.zst`, `.bz2`, and single-stream `.xz`, read directly |

### Delimiters and headers

ViTab samples complete records to detect tab, comma, semicolon, or pipe separators in ordinary text. It uses the file suffix when the sample is inconclusive and falls back to tab otherwise. Add `-d` to choose the input separator yourself, using a character or a preset such as `tab`, `comma`, `semicolon`, `pipe`, or `space`. Use `-H` when the first line is data, then refer to columns by number.

```bash
vitab "my results.csv"
printf 'A|12\nB|25\n' | vitab -H -d pipe --filter '$2 >= 20' --no-tui
```

Double quotes protect delimiters inside values by default. Use `--no-quote` for files whose quotation marks are literal characters, or `--quote` to choose a different ASCII quote character.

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

From the first data row, press **↑** to focus the column header when one is shown. Here, Enter opens column statistics, `s` or `S` sorts, `y` copies the name, and `x` hides the column. Press **↑** again if a file metadata banner is visible, then Enter to inspect it. Press **↓** to move back down to the data.

For an ordinary table, press Enter on a data row, the column header, or the metadata banner. Tab cycles through the two role actions and back to the content, and Enter applies the selected action. In row detail, Left/Right or `[`/`]` move between records. In column statistics opened from a header, `t` switches between the histogram and frequencies. Esc closes the panel at the previous table position.

- **Use as header** makes this row the sole column header. Every earlier source record, including any previous header, becomes file metadata. Later records become data.
- **Use as metadata** moves this record and all earlier records into metadata. Later records are data.
- **Use as data** starts the data section at this record. Earlier records are metadata.

The boundary follows the original file order. Press `u` to undo. Ordinary table exports contain the column header, if present, and the selected data.

## Explore in the terminal

### Edit the table in Vim

For an edit to one or more cells, start with [search and replace](#replace-text-in-visible-cells). Use Vim when you need to edit several values directly or reshape a block of cells.

Press F2 or run `:vi` or `:vim` to edit the current view in Vim. The temporary file contains the visible rows and columns in display order, including the column header when present. Use `:vim --all` for the full table buffer in source order, including hidden rows and columns. `:vim --view` explicitly selects the default view scope. Saving either scope replaces the contents of the active table buffer. Use `:vi +12` to start at physical line 12 of the temporary file.

To edit a region, select cells, rows, or columns in the normal orientation and press F2, or run `:'<,'>vim`. You can also use a row range such as `:2,5vim`. ViTab opens the selected data cells and writes the saved values at their captured positions. A larger result inserts the needed rows below the selection and columns to its right, shifting the surrounding data. A smaller result leaves empty cells inside the old selection.

Press F2 in Vim's table buffer to save and return to ViTab, or use `:wq`. Use `:q!` before saving to discard the edit. ViTab records the last saved result as one undo step. An unchanged buffer creates no step. Use `u` to recover the previous data and view, or `Ctrl+r` to redo the import. A rejected import leaves the temporary file available at the location shown in ViTab.

The command works on ordinary TSV and CSV with standard double quoting and uses the `vim` executable on your PATH. In comparison mode it edits the active pane. File metadata stays attached in ViTab. Use ViTab's usual write commands to export the result.

### Find a value and keep its rows

In a data cell, `/` searches every visible cell separately and `g/` searches each whole row. Both highlight every match. Type a pattern and press Enter to jump to a match. Use `n` and `N` for the next and previous match. Press Esc or run `:nohlsearch` (`:noh` or `:nohls`) to clear the highlighting. Repeating the search shows it again. Search understands regular expressions and ignores case when the pattern is all lowercase. For an exact search using the current cell, press `*` or `#`. In the search prompt, press Up to choose a scope with Left/Right, then Enter or Down to confirm. From the input, Down opens recent searches. At the end of the input, Tab completes a column value and Right accepts a visible inline suggestion. Whole-row search joins visible fields with tabs, so a regex like `soma.*homo` can span columns. The equivalent filter is `$* ~ /soma.*homo/i`.

After a search, press `g=` to keep matching rows or `g!` to exclude them. While typing a search, `Ctrl+s` and `Ctrl+x` apply those actions directly. For a cell's exact value, press `=` to keep it or `!` to exclude it. On a numeric cell, `>` and `<` open editable filters starting with `>=` or `<=` at that value.

To filter by a pattern across all visible columns in one command, use `:g/DMAP1/` to keep matching rows or `:v/DMAP1/` to exclude them.

### Replace text in visible cells

To remove `chr` from numeric contigs in a BED table, move to the `chrom` column, press `v`, and extend the selection with `j`. Type `:s/^chr\([0-9]\+\)$/\1/gc`. ViTab inserts `'<,'>` when you press `:`. Each confirmation shows the row, column, and a before/after preview. In this example `chr1` becomes `1` within the selection, while `chrX` and other columns keep their values.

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

The scope follows the current filter, sort, and visible original columns. Headers, hidden rows and columns, and columns created with `:unpack` are outside the match scope. Edit an unpack source before extracting its fields. Use `:w cleaned.tsv` to export the new view. When exports omit edited cells, ViTab reports the remaining changes and keeps the quit guard active. Use `:clear` for rows excluded by a filter or `_` to restore hidden columns. Export a complete TSV or CSV view to clear the quit guard after cell edits.

### Choose the columns you need

Press `C` to open the column picker. The current visible columns are selected. To build a view from scratch, press `Ctrl+u` with an empty query, type a column name, and press Tab to add it. Try `type`, `seqid`, `start`, `end`, and `strand` from the workbook. Press Enter to apply the chosen order. Use `Ctrl+l` for the checklist view.

For one column, press `x` to hide it, or `s` / `S` to sort by it. Press the same sort key again to clear the sort. Use `:clean` to hide columns whose values are all missing in the current rows. Constant columns with real values stay visible. The status line lists the hidden columns. Cleanup keeps the first visible column if every column is missing and keeps all columns if the view has zero rows. Press `u` to undo a view change, or `Ctrl+r` to redo it.

Press `+` on a column to clear its single-column filters. Conditions shared with other columns remain active. To restore columns hidden with `-`, press `_`, mark the columns with Space, and press Enter. Columns return to their previous positions unless the visible columns were reordered in the meantime. In that case they appear on the right. Both actions can be undone with `u`.

### Read and compare records

Open a fresh workbook view and enter the command below. Lines beginning with `:` are typed inside ViTab and run with Enter.

```text
:filter $type == "gene"
```

The first two gene rows are **DMAP1** and **NRAS** on reference sequence `NC_000001.11`.

1. Press Enter on the first row. Search the details with `/DMAP1`. Use `j` / `k` to move between fields and `J` / `K` to scroll a long value. Space hides or shows missing fields.
2. Press `q` to return to the grid. On the first row, press `V`, then `j`, then Enter to compare the two rows.
3. Press `d` to show only differences. Press `e` to toggle expanded key/value fields.

For rows that are apart, press Space on each to bookmark it, then enter `:cmp` while two to six marked rows are visible. Use `]m` or `[m` to jump between bookmarks. A count or a displayed row number describes the current view. Keep `seqid` and strand in the comparison when checking GFF coordinates.

### Count values and open the rows behind a count

In a fresh workbook view, use `gc` to jump to `type`, then press `K`. The frequency table shows six feature types. Search with `/exon`, press Enter to locate that entry, then Enter again to see its **2,811 rows**. Press `q` to return. In the frequency table, use Space to select several entries before opening their rows.

On a numeric column, `K` shows its distribution. Tab switches between frequencies and bins when both are available. For counts and coordinate bounds by reference sequence, run `:group seqid start:min,end:max`. Enter on a group opens its rows. Available numeric aggregations are `mean`, `median`, `min`, `max`, and `sum`. These are row counts. To count gene features, first keep only `type == "gene"`.

## Write filters

Press `F` to open the filter editor. With an empty rule, start typing right away. If rules are already present, use `i` to edit the selected rule or `o` to add one below it. Press `Ctrl+s` to apply. You can also write a rule directly in the command bar.

```text
:filter $type == "gene" && $strand == "+"
```

Use Tab to complete the current input or the arrow keys to select a suggestion. An Enter that inserts a candidate leaves you in the command bar. Press Enter once the command is ready. `Ctrl+w` deletes the preceding word or punctuation group in text inputs. `Alt+Backspace` does the same when your terminal sends that shortcut. At the `:` prompt, `Ctrl+r` searches command history.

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

Long fields such as GFF `attributes` and VCF `INFO` can be easier to read and filter once their keys have separate columns. After keeping gene rows in the workbook, type `:unpack +attributes:` to see keys and sample values. Run the complete command to add two columns.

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

### SAM alignment records

Open `vitab sample.sam`, or extract SAM from an indexed BAM with samtools.

```bash
samtools view -h sample.bam chr1:100000-110000 | vitab --tui
```

Use `:header` to inspect the SAM header. Row detail describes FLAG bits. Use `:sam flag mapped primary !duplicate` to keep mapped primary records without the duplicate flag. Use `:sam stats` to count the visible records, with MAPQ 255 counted separately as unavailable. Use `:unpack +tags:NM,RG,AS` to expand optional fields.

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

Use `:vcf write subset.vcf` for the original selected records, full VCF header, and every sample. Selected records with cell replacements must be restored before native export. Use `:w review.tsv` to export the visible columns and derived values.

## Compare two files

Run `vitdiff` to compare two files. With the two CSVs from the [quick start](#search-edit-and-save-a-small-table), this comparison matches orders by ID and shows the changed status on order `A01`.

```bash
vitdiff --key id vitab-output/orders.csv vitab-output/orders-reviewed.csv
```

If your installation only provides `vitab`, replace `vitdiff` with `vitab --diff`. To enable the short command with a default Cargo install, run `ln -s vitab ~/.cargo/bin/vitdiff` once. Existing `vitabdiff` links still work.

The shell command opens side-by-side panes by default. Add `-o` for stacked panes. Use `--key id` to match records by a unique column and repeat `--key` for a composite key. From within ViTab, open a second table with `:diffsplit other.tsv` for stacked panes or `:vertical diffsplit other.tsv` for side-by-side panes.

| Task | Keys or command |
| --- | --- |
| Find a change | `]c` / `[c` jump to the next or previous difference. `:diffonly` lists differences. |
| Inspect a changed record | Press Enter on a changed row to open **Row differences** at the first changed field. Use `Ctrl+f` / `Ctrl+b` to page, `Ctrl+d` / `Ctrl+u` for half pages, and Enter on a field to read its full values. Use `:diffdetail` to inspect the current paired row. |
| Inspect columns or file metadata | `:diffcolumns` compares column mappings and headers. `:diffmeta` compares file metadata. Press `g` then Enter to open regular row details, including header and metadata controls. |
| Switch panes or orientation | Press `Ctrl+w`, then `w` to switch, `H` for side by side, or `K` for stacked. |

Changed cells carry the strongest highlight. Changed rows and column headings provide context, and a divider separates the panes. You can hide a column with `-`, hide a row with `dd`, and undo with `u` in the active pane. Moving to a column also brings its peer into view. When the orders can align, blank placeholders keep unmatched rows or columns lined up with the other pane. Row wrapping, pinned columns, or transposing can limit this alignment.

Use `:q` or Ctrl+w then `q` or `c` to close the current pane with no unsaved changes. Use `:q!` or `ZQ` to discard that pane’s changes and close it, or `:wq` to save it and close it. The remaining pane keeps its changes and fills the terminal. Use `:qa` to quit all panes when saved, or `:qa!` to discard changes in all panes and quit.

Shell-launched comparisons keep six context rows on each side of a change and fold longer unchanged spans into a counted line. Press `zo` on that line to open it. To close it again, move to a row inside the opened span and press `zc`. Use `za` to toggle the current fold and `zi` to turn folding for the comparison off or back on. `gg` moves to the top with folds intact. Export still uses the full current table view.

In aligned panes, `j` and `k` scroll from the edge of the visible grid, counting a fold as one screen row. Each pane has its own jump history. After a search, row address, or difference jump, use Ctrl+o to go back and Ctrl+i (or Tab in Normal mode) to go forward.

With redirected output or `--no-tui`, `vitdiff` writes JSON Lines and exits with 0 for equal tables, 1 for differences, or 2 for an error.

By default, comparison aligns records by their decoded contents and compares fields in physical column order. The header participates as a record. Blank or repeated names are supported, and moving columns changes their values at those positions. To correct a header, press `g` then Enter on the intended record, and use Tab to select the header role. Use `--columns name` to prefer unique column names. Run `:diffmeta` to inspect file metadata differences. Metadata-only differences emit `metadata` records in JSON Lines and return exit code 1.

## Remove rows or columns and repeat an edit

Press `dd` to remove the current row, or `3dd` to remove three visible rows starting at the cursor. Press `x` to remove the current column. Use `V` to select whole rows or `Ctrl+v` to select whole columns, then press `d` to remove the selection. Use a `v` rectangle to copy or export cells.

Press `.` in the table body to repeat the last edit at the cursor. After `3dd`, `.` removes three more rows. `2.` changes the count to two. After `x`, `.` removes a column instead. Search, filters, and sorting preserve the last edit. Switching sheets clears it. Each comparison pane remembers its own last edit. Press `u` to undo each removal or use `_` to restore selected columns. Use `:w result.tsv` to export the resulting view.

## Export

When saving the full, non-transposed view of an ordinary text table with `:w` or `:saveas`, ViTab writes the file metadata above the table header and data in TSV, CSV, and their gzip variants. Metadata that could otherwise be read as a table row gets a comment prefix. Range, selection, and bookmark exports contain just the requested table content.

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

Press `V` to select rows or `Ctrl+v` to select columns. Use `:'<,'>w` with a destination to write the selection. The range identifies the selection when you use `:` from Visual mode. Use `y` or `Y` to copy a selection, with `Y` including column headers when available. When the clipboard is unavailable, save the view to a file.

Plain `:w` protects existing files, though it can update a destination established with `:saveas`. Use `:w!` for an intentional replacement. An Excel export creates one worksheet of values, omitting formulas, styles, and other sheets. Use a new workbook filename. ViTab protects native bioinformatics files from in-place export. Use TSV for a table view. Use `:bed write` and `:sam write` for native BED and SAM output.

Batch exports use `-o`, which can replace an existing destination. A `.md` or `.markdown` path selects Markdown by extension and `.xlsx` writes a data-only workbook.

```bash
mkdir -p vitab-output
vitab "$book" --head 5 -o vitab-output/preview.md
vitab "$book" --filter '$type == "gene"' --unpack attributes:gene,gene_biotype \
  --cut gene,seqid,start,end,strand,gene_biotype -o vitab-output/gene-features.xlsx
```

## Run a repeatable pipeline

ViTab applies operations in the order you write them. Keep a column until the steps that use it are finished. This example matches the [bundled gene list](examples/genelist.txt) after extracting the name from `attributes`. It writes a Markdown table containing **RET**.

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
| Edit or change the view | `dd` remove row, `x` remove column, `.` repeat last edit, `u` / `Ctrl+r` undo or redo, `C` select columns, `s` / `S` sort |
| Inspect and summarize | Enter for row detail, `K` for column statistics, `V` then Enter on two to six selected rows to compare |
| Select and copy | `v` for a rectangle, `V` for rows, `Ctrl+v` for columns, Space to bookmark, `y` for the cell or selection, `Y` for the current row or a selection with headers |
| Read a wide table | `:pin 1` freezes the first column, `:unpin` clears pins, `:set wrap` wraps long cells, `:set colwidth=40` adjusts width, `:transpose` swaps rows and columns |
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
| Everything is in one column | Set the input delimiter with `-d comma`, `-d tab`, or another suitable preset |
| The first line became a header | Reopen an ordinary text table with `-H` and refer to columns as `$1`, `$2`, and so on |
| A column name is rejected | Confirm its spelling with `gc` or Tab. Use `${Column Name}` for headers that contain spaces or punctuation |
| Search jumps but the row count stays the same | Press `g=` to turn the last search into a filter |
| `q` leaves ViTab open | It closes the active panel or removes a filter or drill-down. Use `:q` to exit |
| `:clear` leaves earlier steps in effect | Use `u` to reach the earlier view, or reopen the source and apply the steps again |
| The export already exists | Pick a different destination, or use `:w!` / `:tomd!` to replace it intentionally |
| The copied data is missing | Check the clipboard status message. Some remote terminals handle copy requests through the terminal. File export works in either case |

ViTab is distributed under the [MIT License](LICENSE).

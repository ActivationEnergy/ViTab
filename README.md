# ViTab

[简体中文](README.zh-CN.md) · [Full manual in Chinese](https://activationenergy.github.io/apps/vitab/docs/) · [English v0.4.0 reference](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md) · [Five offline demos](examples/demos/README.md) · [Download](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.5.1)

**Inspect, filter, edit, and compare tables in the terminal.** Navigate with the arrow keys or Vim motions, bring distant columns together, and compare exports by ID.

Each command below is a separate example. Substitute your own filenames or start with the [three-row CSV exercise](#search-edit-and-save-a-small-table).

```bash
vitab orders.csv
vitab results.tsv.gz --head 20 --no-tui
vitab --diff --key id before.tsv after.tsv
```

[Install](#quick-start) · [First edit](#search-edit-and-save-a-small-table) · [Workbook walkthrough](#follow-the-workbook-demos) · [Compare files](#compare-two-files) · [Shell pipelines](#run-a-repeatable-pipeline) · [Keys](#key-reference)

## Quick start

### Install with Homebrew

On macOS and 64-bit Linux (x86_64 or ARM64), Homebrew installs `vitab`, the comparison commands `vitdiff` and `vitabdiff`, and shell completions.

```bash
brew install activationenergy/tap/vitab
vitab --version
```

For an existing installation, run `brew update` followed by `brew upgrade activationenergy/tap/vitab`.

### Download a prebuilt binary

Download the file for your platform from the [v0.5.1 downloads](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.5.1) and verify it against `SHA256SUMS.txt`. On macOS, extract the archive and open a terminal in the directory containing the executable. On Linux, name the downloaded file `vitab` and run `chmod +x ./vitab`.

Run `./vitab --version` to check the installation. If the executable is outside your `PATH`, replace `vitab` in later examples with the path to the executable.

### Install from source

With Rust and Cargo installed, run this command from the ViTab repository root, the directory containing `Cargo.toml`.

```bash
cargo install --path . --locked
```

### Search, edit, and save a small table

The shell examples use Bash or Zsh. Run these two commands in an empty directory. The first creates or replaces `orders.csv`. The second opens it in ViTab.

```bash
printf 'id,item,status\nA01,Notebook,pending\nA02,Pen,ready\nA03,Folder,pending\n' > orders.csv
vitab orders.csv
```

**Continue inside ViTab.** Type the leading `/` or `:` and press Enter to run a search or command. For `gg`, press `g` twice. For `Ctrl+r`, hold Ctrl and press r. Row numbers start at the first data record.

1. Press Enter to inspect the first order and `q` to close the detail view.
2. Type `/pending` and press Enter. Press `n` to visit the next match. All three rows are still visible. Press `g` followed by `=` to keep just the two matching rows. Press `q` to remove that filter.
3. Press `gg` to return to row 1. Run `:s/pending/reviewed/c`. The final `c` asks for confirmation. Press `y` to accept. This command acts on the current row, so A01 changes to `reviewed` and A03 stays `pending`. Press `u` to undo and `Ctrl+r` to redo.
4. Run `:w reviewed.csv` to write all three rows to a new file, then `:q` to quit. The original `orders.csv` stays intact.

Back in your shell, run `vitab --diff --key id orders.csv reviewed.csv` to inspect the change. Run `:qa` to close both panes. An exit code of 1 means the comparison found a difference.

## Open files

| Input | Command or supported formats |
| --- | --- |
| CSV, TSV | `vitab orders.csv`, `vitab results.tsv` |
| Excel workbooks | `vitab data.xlsx --list-sheets` lists worksheets. `vitab data.xlsx --sheet 1` opens the first one. |
| Directories and ZIP archives | `vitab .` browses the current directory. `vitab results.zip` lets you select a file in the archive. |
| Compressed text | `.gz`, `.bgz`, `.zst`, `.bz2`, single-stream `.xz` |
| Specialized formats | GFF/GFF3, GTF, BED, narrowPeak, broadPeak, bedGraph, SAM, VCF |

### A pipe character as a delimiter or a shell operator

ViTab treats the first row of ordinary text as column names by default. Suppose `data.txt` has no header and starts with `A01|Notebook|pending`. Use `-H` to keep that first row as data and `-d '|'` to split it into three columns.

```bash
vitab -H -d '|' data.txt
```

`-d pipe` means the same thing as `-d '|'`. Quote the literal `|` so the shell passes it to ViTab. Use `-d tab` for tabs or `-d comma` for commas.

Try it without a file. Here `printf` generates two rows. The unquoted `|` pipes them into ViTab, and `--tui` opens the interactive grid. Run `:q` to quit.

```bash
printf 'A01|Notebook|pending\nA02|Pen|ready\n' | vitab -H -d '|' --tui
```

[Input formats and file navigation](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#open-files)

## Follow the workbook demos

The first four recordings use the [example workbook](examples/GRCh38.p14_genomic.gff.example.xlsx). The fifth uses [two order tables](#try-the-changes-only-view). Download [ViTab-demos.html](examples/demos/ViTab-demos.html) and open it in a browser to watch all five offline with English or Chinese captions.

Run the command below from the repository root. If you downloaded the files separately, put the workbook and the [gene list](examples/genelist.txt) in an `examples/` folder under your current directory. The [compressed annotation table](examples/GRCh38.p14_genomic.gff.example.gz) contains the same records.

```bash
vitab examples/GRCh38.p14_genomic.gff.example.xlsx
```

Start each workbook demo with the original view. To discard practice changes, run `:q!` and reopen the workbook. After extracting columns, keep the view open for the list match.

### Choose the columns you need

1. Press uppercase `C` to open the column picker. With the search box empty, press `Ctrl+u` to clear the checkmarks. Your data stays intact.
2. Type `seqid` and press Tab to add the column. Enter the column name `type` and press Tab again.
3. Type `st` and press Tab twice to add `start` and `strand`. Press ←, type `end`, and press Tab to insert it between them.
4. Press Enter to apply. The columns should now read `seqid`, `type`, `start`, `end`, `strand`.
5. Press `g` followed by `c`, enter the column name `type`, and press Enter to jump to that column. The first row contains `gene`. Press `=` to keep rows with the same value. You should see 42 of 5,328 rows. Press `q` to remove the filter while keeping the five columns.

### Read and compare records

With the full workbook open, run `:filter $type == "gene"`. Press Enter on the first row to read the long fields, then `q`. Press `V`, `j`, and Enter to compare DMAP1 with NRAS. Press `d` to show only differences. Key-value fields start expanded. Press `e` to collapse them and again to expand them. Press `q` to close the comparison and `q` again to remove the filter.

### Count values and open the rows behind a count

Press `g` followed by `c`, enter the column name `type`, and press Enter. Press uppercase `K` to open the column summary. Type `/exon`, press Enter to select the entry, then Enter again to open the 2,811 matching rows. Press `q` to return to the summary and `q` again to close it.

### Extract columns

Run these commands one at a time in the full workbook. `:unpack` extracts the values of `gene` and `gene_biotype` from `attributes` into two new columns. The leading `+` keeps the source column visible until `:cut` narrows the view to the three named columns.

```text
:filter $type == "gene"
:unpack +attributes:gene,gene_biotype
:cut gene,gene_biotype,seqid
```

### Match a list from another file

Keep the view from the previous step and run `:filter $gene in @examples/genelist.txt:$1` inside ViTab. Here `$gene` is the extracted column and `$1` is the first column of the list file. Only **RET** matches. Run `:w matched.tsv` to save the result.

Run `:cli` to copy the pipeline, including the list filter. The command keeps the path and column selector. Run it from the same directory to use the latest list, or change the path to use a different list. An open view keeps its matches until you reapply the filter.

## Compare two files

When rows move, use `--key id` to pair records by ID. Each ID must be unique within each file. To match on a combination of columns, use `--key batch --key id`. ViTab compares columns by position by default. If columns have moved, add `--columns name` to prefer unique column names. Homebrew users can write `vitdiff` in place of `vitab --diff`.

### Try the changes-only view

Use an empty directory. This creates or replaces two example files.

```bash
printf 'id\tdate\tstatus\titem\nA01\t2026/12/16\topen\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\topen\tBook\n' > before.tsv
printf 'id\tdate\tstatus\titem\nA01\t2026-12-16\tdone\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\tready\tBook\n' > after.tsv
vitab --diff --key id before.tsv after.tsv
```

Run `:diffonly` to show changed fields. Row 2 disappears because it matches. In row 1, the date separators changed from `/` to `-` and the status changed too. In row 3, only the status changed. The blank date cells mean the dates match. Press `j` and Enter to locate the status in the full view. Run `:qa` to close both panes.

For scripts, `vitab --diff --key id before.tsv after.tsv --no-tui` emits JSON Lines. Exit codes are 0 for equal, 1 for differences, and 2 for errors. See [comparison and field transfer](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#compare-two-files).

## Run a repeatable pipeline

Run this example in your shell. `--filter` keeps pending orders at least seven days old, `--cut` selects two columns in the order shown, and `--sort days:nr` sorts by age, oldest first. The `n` requests numeric sorting and `r` reverses the order. Single quotes keep the shell from expanding `$status` and `$days` as variables.

```bash
printf 'id,status,days\nA01,pending,9\nA02,ready,12\nA03,pending,2\nA04,pending,11\n' |
  vitab -d comma --filter '$status == "pending" && $days >= 7' \
    --cut id,days --sort days:nr --no-tui
```

```csv
id,days
A04,11
A01,9
```

Operations run from left to right. `--no-tui` prints text. Replace it with `-o new.csv` to write a file, which may replace an existing target.

In the grid, `:cli` copies the processing steps as a shell command. Since 0.5.1 the command can include external lists such as `@list.tsv:$gene`. Each run reads the table and list again. Use `:w` to save the current result or manual edits.

## Key reference

| Task | Keys |
| --- | --- |
| Navigate | Arrow keys, `h j k l`, `gg`, `G`, `gc`, `/`, `n`, `N` |
| Filter, pick columns, sort, summarize | `F`, `C`, `s` / `S`, `K` |
| Select cells, rows, columns | `v`, `V`, `Ctrl+v`. Copy with `y`, include headers with `Y` |
| Edit and undo | `cw` replaces a value, Esc applies it (or dismisses suggestions first), `Ctrl+c` cancels the draft, `u` undoes, `Ctrl+r` redoes |
| Review | `:diffself` compares to the save point, `:diffself opened` to the initial table |
| Help and exit | F1 or `:help`, `q` goes back, `:q` closes, `:q!` discards unsaved changes |

## BED coverage, merging and saving

Open a BED file and run `:bed stats`. The status line shows two lengths for the visible rows. **Row sum** adds every interval. **Union** counts each covered base once per chromosome, regardless of name or strand. For example, `[100, 200)`, `[150, 250)` and another `[100, 200)` on chr1 give **300 bp** in total and **150 bp** of coverage. BED12 uses the outer span, including gaps between blocks.

- `:bed merge` joins overlapping or adjacent intervals on each chromosome. BED3 stays BED3. For BED4–6, the result is BED4 with distinct names joined by `;`. Score and strand are discarded.
- To keep the original, use `:w merged.bed` to write a new file. Use `:saveas merged.bed` instead to make it the target of future saves.
- In v0.5.0, `:w` can save ordinary edits to the original uncompressed BED file. After merging, overwriting the original requires `:w!` and then `y`. Review the path, row count and fields first. Press `n` or Esc to cancel.

The archived v0.4.0 guide predates native BED saving. Use the instructions above for current versions.

## Export

`:w result.tsv` writes the visible rows and columns in their current order. To update the same copy with subsequent `:w` commands, use `:saveas work.csv` first. Excel export writes one data-only worksheet without formulas, formatting, or other sheets. The original workbook is protected.

If `:w` reports that the file already exists, the command line stays open. Edit the filename and press Enter, or press Esc to cancel.

If a filter or hidden column leaves edits out of an export, ViTab warns you about unsaved changes. Use `:clear` to remove temporary filters. Press `_` to open the hidden-column list, select the columns to restore with Space, then press Enter. Check `:diffself` before saving a complete copy.

## Documentation

[Full Chinese manual](https://activationenergy.github.io/apps/vitab/docs/) · [Filter expressions](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#write-filters) · [Editing and paste](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#edit-and-paste-cells) · [BED, SAM and VCF](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#bed-and-vcf) · [Troubleshooting](https://github.com/ActivationEnergy/ViTab/blob/v0.4.0/README.md#troubleshooting)

[MIT license](LICENSE) · [Report an issue](https://github.com/ActivationEnergy/ViTab/issues)

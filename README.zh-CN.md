# ViTab

[English](README.md) · [完整用户手册](https://activationenergy.github.io/apps/vitab/docs/) · [五段离线演示](examples/demos/README.md#简体中文) · [下载 v0.5.1](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.5.1)

**在终端里查看、筛选、编辑和比较表格。** 用方向键或 Vim 按键浏览数据，把需要的列排在一起，按 ID 对比两次导出的结果。

下面是三个独立的示例。把文件名换成自己的，或从[三行 CSV 练习](#搜索编辑并另存一张小表)开始。

```bash
vitab orders.csv
vitab results.tsv.gz --head 20 --no-tui
vitab --diff --key id before.tsv after.tsv
```

[安装](#快速上手) · [第一次编辑](#搜索编辑并另存一张小表) · [工作簿练习](#跟着工作簿演示练习) · [文件对比](#比较两个文件) · [批处理](#可重复的命令行流程) · [按键](#快捷键速查)

## 快速上手

### 用 Homebrew 安装

在 macOS 或 64 位 Linux（x86_64、ARM64）上，Homebrew 会安装 `vitab`、文件对比命令 `vitdiff` 和 `vitabdiff`，以及 Shell 补全。

```bash
brew install activationenergy/tap/vitab
vitab --version
```

已安装的用户先运行 `brew update`，再运行 `brew upgrade activationenergy/tap/vitab`。

### 直接下载

也可以从[下载目录](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.5.1)下载对应平台的文件，用 `SHA256SUMS.txt` 核对校验值。macOS 用户解压后进入程序所在目录。Linux 用户将下载的可执行文件命名为 `vitab`，再运行 `chmod +x ./vitab`。

运行 `./vitab --version` 检查版本。如果程序所在目录不在 `PATH` 中，后面的示例请把 `vitab` 换成程序路径。[安装、升级和补全](https://activationenergy.github.io/apps/vitab/docs/install/)

### 从源码安装

安装 Rust 和 Cargo 后，在 ViTab 仓库根目录（含 `Cargo.toml` 的目录）运行下面的命令。

```bash
cargo install --path . --locked
```

### 搜索、编辑并另存一张小表

以下 Shell 示例使用 Bash 或 Zsh。在空目录里运行下面两行。第一行会创建或覆盖 `orders.csv`，第二行在 ViTab 中打开它。

```bash
printf 'id,item,status\nA01,Notebook,pending\nA02,Pen,ready\nA03,Folder,pending\n' > orders.csv
vitab orders.csv
```

**接下来的操作在 ViTab 里完成。** 以 `/` 或 `:` 开头的内容要连同首字符输入，按 Enter 执行。`gg` 表示连按两次 `g`，`Ctrl+r` 表示按住 Ctrl 再按 r。行号从第一条数据算起。

1. 按 Enter 查看第一条订单的字段，按 `q` 关闭详情。
2. 输入 `/pending` 并回车，按 `n` 跳到下一处匹配。搜索只移动光标，表中仍有三行。依次按 `g`、`=` 筛出两条匹配记录，再按 `q` 撤掉这层筛选。
3. 按 `gg` 回到第一行，执行 `:s/pending/reviewed/c`。末尾的 `c` 表示逐处确认。按 `y` 接受替换。命令只作用于当前行，因此 A01 变为 `reviewed`，A03 仍是 `pending`。按 `u` 撤销，按 `Ctrl+r` 重做。
4. 执行 `:w reviewed.csv` 把三行写到新文件，再执行 `:q` 退出。原始的 `orders.csv` 保持不变。

在 Shell 运行 `vitab --diff --key id orders.csv reviewed.csv` 检查刚才的修改。执行 `:qa` 退出两个窗格。发现差异时程序返回退出码 1，表示比较成功并找到了变化。

## 打开文件

| 输入类型 | 打开方式或支持的格式 |
| --- | --- |
| CSV、TSV | `vitab orders.csv`、`vitab results.tsv` |
| Excel 工作簿 | `vitab data.xlsx --list-sheets` 列出工作表，`vitab data.xlsx --sheet 1` 打开第一张 |
| 文件夹或 ZIP | `vitab .` 浏览当前目录，`vitab results.zip` 浏览压缩包，再选文件 |
| 压缩文本 | 支持 `.gz`、`.bgz`、`.zst`、`.bz2`、单流 `.xz` |
| 专业格式 | GFF/GFF3、GTF、BED、narrowPeak、broadPeak、bedGraph、SAM、VCF |

### 竖线作分隔符，还是 Shell 管道？

普通文本默认把第一行当作列名。假设 `data.txt` 没有表头，第一行是 `A01|Notebook|pending`。用 `-H` 把第一行当作数据，用 `-d '|'` 指定竖线分隔，打开后会看到三列。

```bash
vitab -H -d '|' data.txt
```

`-d pipe` 和 `-d '|'` 等价。直接写竖线时要加引号，否则 Shell 会把它当作管道符。制表符和逗号可以分别写成 `-d tab` 和 `-d comma`。

没有 `data.txt` 也能试。下面的 `printf` 生成两行数据，引号外的 `|` 把数据传给 ViTab。`--tui` 打开交互界面，输入 `:q` 并回车退出。

```bash
printf 'A01|Notebook|pending\nA02|Pen|ready\n' | vitab -H -d '|' --tui
```

[输入格式与 ZIP](https://activationenergy.github.io/apps/vitab/docs/files/) · [修正表头](https://activationenergy.github.io/apps/vitab/docs/headers/)

## 跟着工作簿演示练习

前四段录屏使用[示例工作簿](examples/GRCh38.p14_genomic.gff.example.xlsx)，第五段使用[两张订单表](#练习只看差异)。下载[离线播放器](examples/demos/ViTab-demos.html)，用浏览器打开即可观看全部录屏和双语按键说明。

在仓库根目录运行下面的命令。单独下载样例时，请把工作簿和[配套名单](examples/genelist.txt)都放在当前目录下的 `examples/` 文件夹中。也可以打开包含相同记录的[压缩注释表](examples/GRCh38.p14_genomic.gff.example.gz)。

```bash
vitab examples/GRCh38.p14_genomic.gff.example.xlsx
```

选列、记录对比、频数统计和字段提取都从原始工作簿开始。只做练习时，可用 `:q!` 放弃当前改动，重新打开工作簿。提取字段后不要退出，直接继续做名单匹配。

### 只留下要看的列

1. 按大写 `C` 打开选列器。搜索框为空时按 `Ctrl+u` 清除勾选，原始数据不受影响。
2. 输入 `seqid`，按 Tab 加入这一列。输入 `type`，再按 Tab。
3. 输入 `st`，连按两次 Tab 加入 `start` 和 `strand`。按 ←，输入 `end`，再按 Tab 将它插在两列之间。
4. 按 Enter 应用。现在从左到右应该是 `seqid`、`type`、`start`、`end`、`strand`。
5. 依次按 `g`、`c`，输入 `type` 并回车，跳到该列。第一行的值是 `gene`。按 `=` 保留同值记录，5,328 行中应剩 42 行。按 `q` 撤掉筛选，仍只显示刚选的五列。

### 读详情和并排对比

在完整工作簿中执行 `:filter $type == "gene"`。在第一行按 Enter 读长字段，按 `q` 返回。按 `V`、`j`、Enter 并排查看 DMAP1 和 NRAS，按 `d` 只看差异。键值字段默认展开，按 `e` 收起，再按一次展开。按 `q` 关闭对比，再按 `q` 退掉筛选。

### 看频数，再打开对应的记录

依次按 `g`、`c`，输入 `type` 并回车。按大写 `K` 打开这一列的统计面板。输入 `/exon`，回车定位，再回车打开 2,811 条记录。按 `q` 返回统计，再按 `q` 关闭面板。

### 把字段提取成列

在完整工作簿中逐行执行下面的命令。`:unpack` 从 `attributes` 中提取 `gene` 和 `gene_biotype` 两个键的值，各生成一列。`+` 让原列继续显示，最后的 `:cut` 再把视图缩到指定的三列。

```text
:filter $type == "gene"
:unpack +attributes:gene,gene_biotype
:cut gene,gene_biotype,seqid
```

### 用另一个文件里的名单筛选

保留上一步的视图，在 ViTab 中执行 `:filter $gene in @examples/genelist.txt:$1`。`$gene` 是刚提取的列，`$1` 指名单文件的第一列。只有 **RET** 匹配。用 `:w matched.tsv` 另存。[字段提取与名单匹配](https://activationenergy.github.io/apps/vitab/docs/unpack/)

输入 `:cli` 复制整条命令，最后的名单筛选也会保留。命令里写的是文件路径和列号。回到同一目录重新运行，就会读取最新的名单，换个路径也可以用另一份名单。已经打开的表格会保留原来的匹配结果，重新应用条件后才会更新。

## 比较两个文件

行序变化时，用 `--key id` 按编号配对。每张表内的 `id` 都要唯一。若要用多列共同标识一行，可写成 `--key batch --key id`。默认按列的位置比较，列序也变了就加 `--columns name`，优先按唯一列名配对。Homebrew 用户也可以把 `vitab --diff` 写成 `vitdiff`。

### 练习只看差异

在空目录建两张表，文件已存在时会覆盖同名练习文件。

```bash
printf 'id\tdate\tstatus\titem\nA01\t2026/12/16\topen\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\topen\tBook\n' > before.tsv
printf 'id\tdate\tstatus\titem\nA01\t2026-12-16\tdone\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\tready\tBook\n' > after.tsv
vitab --diff --key id before.tsv after.tsv
```

执行 `:diffonly`。两边只显示有变化的字段。第 2 行完全相同，会暂时隐去。第 1 行的日期分隔符从 `/` 变成 `-`，状态也变了。第 3 行只有状态变化，日期留白表示两边的值相同。按 `j` 再按 Enter，回到完整视图的第 3 行状态格。执行 `:qa` 退出。

在脚本中使用 `vitab --diff --key id before.tsv after.tsv --no-tui` 输出 JSON Lines。退出码 0 表示相同，1 表示有差异，2 表示出错。[配对、传值和退出码](https://activationenergy.github.io/apps/vitab/docs/compare/)

## 可重复的命令行流程

在 Shell 中运行下面的示例。`--filter` 只留状态为 `pending` 且等待至少 7 天的记录，`--cut` 按指定顺序输出两列，`--sort days:nr` 按等待天数降序排列。`n` 表示按数值排序，`r` 表示反转顺序。用单引号包住筛选表达式，避免 Shell 把 `$status` 和 `$days` 当作变量展开。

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

这些操作从左到右执行。`--no-tui` 直接输出文本，换成 `-o new.csv` 则写入文件，已有目标可能被替换。

在交互界面输入 `:cli`，可以把处理步骤复制成一条 Shell 命令。从 0.5.1 开始，命令也会保留 `@名单文件:$列名` 这样的引用。重跑时会重新读取主表和名单。要保留当前结果或手工修改，请用 `:w` 另存。

## 快捷键速查

| 任务 | 按键 |
| --- | --- |
| 移动与定位 | 方向键、`h j k l`、`gg`、`G`、`gc`、`/`、`n`、`N` |
| 筛选、选列、排序、统计 | `F`、`C`、`s` / `S`、`K` |
| 选矩形、行、列 | `v`、`V`、`Ctrl+v`。`y` 复制，`Y` 附带表头 |
| 编辑与撤销 | `cw` 改写，Esc 提交（候选打开时先收起），`Ctrl+c` 取消草稿，`u` 撤销，`Ctrl+r` 重做 |
| 查看改动 | `:diffself` 对照保存点，`:diffself opened` 对照打开时的表 |
| 帮助与退出 | F1 或 `:help`，`q` 退一层，`:q` 关闭，`:q!` 放弃未保存修改 |

## 统计 BED 覆盖长度、合并区间与保存

打开 BED 文件后运行 `:bed stats`。底栏的 `row sum` 把当前可见行的区间长度逐行相加。**`union` 按染色体计算覆盖长度，每个碱基只算一次**，不区分名称或正负链。比如 chr1 上有 `[100, 200)`、`[150, 250)` 和一条重复的 `[100, 200)`，`row sum` 是 **300 bp**，`union` 是 **150 bp**。对于 BED12，两者都按整段起止坐标计算，包含各块之间的间隔。

- `:bed merge` 合并同一染色体上重叠或首尾相接的区间。BED3 仍为三列。BED4 至 BED6 合并后保留四列，第四列名称去重后用 `;` 连接，分数和链方向会丢失。
- 要保留原件，用 `:w merged.bed` 写到新文件。如果希望后续的 `:w` 都更新这份副本，改用 `:saveas merged.bed`。
- 从 v0.5.0 开始，普通未压缩的 BED 文件在编辑后可以用 `:w` 保存回原件。合并后若要覆盖原件，先输入 `:w!`，核对路径、记录数和将丢失的字段，再按 `y` 确认。按 `n` 或 Esc 取消。

## 导出

`:w result.tsv` 按当前顺序写出可见的行和列。若想以后直接用 `:w` 更新同一份副本，先执行 `:saveas work.csv`。导出为 Excel 时只写一张数据工作表，不保留公式、样式或其他工作表。原工作簿受保护。

如果 `:w` 提示新文件名已被占用，命令栏会保持打开。直接改成另一个文件名并回车，或按 Esc 取消。

如果导出时有修改被筛掉或隐藏，ViTab 会提示还有未保存的内容。用 `:clear` 清除临时筛选。按 `_` 打开隐藏列列表，用空格勾选要恢复的列，再按 Enter。用 `:diffself` 核对修改后，另存完整副本。

## 完整手册

[文件与管道](https://activationenergy.github.io/apps/vitab/docs/files/) · [筛选表达式](https://activationenergy.github.io/apps/vitab/docs/filters/) · [分组与计算](https://activationenergy.github.io/apps/vitab/docs/analysis/) · [编辑与粘贴](https://activationenergy.github.io/apps/vitab/docs/editing/) · [替换与 Vim](https://activationenergy.github.io/apps/vitab/docs/replace/) · [安全保存](https://activationenergy.github.io/apps/vitab/docs/export/) · [命令索引](https://activationenergy.github.io/apps/vitab/docs/commands/) · [常见问题](https://activationenergy.github.io/apps/vitab/docs/troubleshooting/)

[MIT 许可证](LICENSE) · [反馈问题](https://github.com/ActivationEnergy/ViTab/issues)

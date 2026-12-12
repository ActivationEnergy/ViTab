# ViTab

[English](README.md) · [观看离线演示](examples/demos/README.md#简体中文)

ViTab 是一个在终端里阅读、搜索和编辑表格数据的工具。打开 CSV、TSV 或 Excel 工作簿，找到需要的记录，编辑后另存。还可以用 `vitdiff` 比较两个文件，或在命令行里重复同一套处理步骤。

[快速上手](#快速上手) · [打开文件](#打开文件) · [在表格里操作](#终端交互) · [写筛选条件](#写筛选条件) · [把字段提取成列](#把字段提取成列) · [BED 与 VCF](#bed-与-vcf) · [比较两个文件](#比较两个文件) · [导出](#导出) · [命令行](#可重复的命令行流程) · [快捷键速查](#快捷键速查) · [常见问题](#常见问题)

## 快速上手

### 用 Homebrew 安装

macOS 用户可以用一条命令同时安装 `vitab` 和 `vitdiff`。

```bash
brew install activationenergy/tap/vitab
```

### 从源码安装

准备好当前稳定版 Rust 工具链，在终端进入包含 `Cargo.toml` 的目录，再运行下面两条命令。

```bash
cargo install --path . --locked
vitab --version
```

也可以用 `cargo build --release --locked` 编译，把下文的 `vitab` 换成 `./target/release/vitab`。

### 搜索、编辑并另存一张小表

可以直接打开自己的 CSV，也可以在终端创建一个三行数据的练习文件。

```bash
mkdir -p vitab-output
printf 'id,item,status\nA01,Notebook,pending\nA02,Pen,ready\nA03,Folder,pending\n' > vitab-output/orders.csv
vitab vitab-output/orders.csv
```

1. 用方向键移动。按 **Enter** 查看当前行的字段，按 **q** 回到表格。
2. 输入 `/pending` 并按 **Enter**，按 `n` 跳到下一处。按 `g=` 保留两条匹配记录，按 `q` 恢复三条记录。搜索用来定位，筛选决定当前显示哪些行。
3. 按 `gg` 回到第一条数据。输入 `:s/pending/reviewed/c`，按 `y` 确认。第一条订单的状态会变成 `reviewed`，第三条仍为 `pending`。按 `u` 撤销，按 `Ctrl+r` 重做。
4. 用 `:w vitab-output/orders-reviewed.csv` 将当前视图另存，再用 `:q` 退出。原始 `orders.csv` 仍可用来练习。

以 `:` 开头的命令在 ViTab 内输入，按 **Enter** 执行。大写快捷键需要按 Shift，`gg` 这类组合键按顺序敲。按 **F1** 或输入 `:help` 打开帮助，再用 `/` 查找按键或命令。

### 跟着工作簿演示练习

打开随附的 [GRCh38.p14 示例工作簿](examples/GRCh38.p14_genomic.gff.example.xlsx)。后面的命令会继续用到 `book` 这个变量。换了一个终端窗口，就再执行一遍赋值命令。

```bash
book=examples/GRCh38.p14_genomic.gff.example.xlsx
vitab "$book"
```

Shell 示例采用 Bash 或 Zsh 写法。Fish 用户用 `set book examples/GRCh38.p14_genomic.gff.example.xlsx` 设置变量，下文的 `bed` 和 `vcf` 也一样。

进入 ViTab 后，先用方向键在表格里移动，再试这三步。

1. 在第一行按 **Enter**，查看这一行的完整字段，包括长长的 `attributes`。按 **q** 回到表格。
2. 依次按 **g**、**c**，输入 `type`，再按 **Enter**。光标会跳到 `type` 列，第一行的值是 `gene`。
3. 按 **=** 保留同值的记录。此时会从 **5,328 条**注释中留下 **42 条**。按 **q** 撤掉这层筛选。

四段离线演示分别展示选列和筛选、阅读和对比记录、按频数下钻、提取字段并匹配名单。每段都有双语步骤说明，可按进度条上的标记跳转。 [查看演示指南](examples/demos/README.md#简体中文)

状态栏的 `[RO]` 表示工作簿以只读方式打开。要保存结果，将当前视图导出为新 TSV、CSV，或只含数据的 XLSX。 [导出方式](#导出)

工作簿使用公开的 GRCh38.p14 参考注释。也可以直接打开随附的[压缩 GFF](examples/GRCh38.p14_genomic.gff.example.gz)，查看同一批记录。 [NCBI GRCh38.p14 参考组装](https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14)

## 打开文件

文件名有空格时，用引号把路径括起来。普通文本默认用第一行作表头，ViTab 也会按生信文件的格式读取表头。

| 输入 | 支持的格式 |
| --- | --- |
| 分隔文本 | TSV、CSV、自定义分隔符，以及通过管道送入的数据 |
| 电子表格 | `.xlsx`、`.xlsm`、`.xls`、`.xlsb`、`.ods`，可选择工作表。默认构建已包含 Excel 支持 |
| 生信文件 | GFF/GFF3、GTF、VCF、BED、SAM、narrowPeak、broadPeak、bedGraph |
| 压缩文本 | 可直接读取 `.gz`、`.bgz`、`.zst`、`.bz2` 和单流 `.xz` |

### 分隔符和表头

打开普通文本时，ViTab 会采样完整记录，探测制表符、逗号、分号或竖线。样本不足以判断时，先按后缀选择，再以制表符为默认。也可以用 `-d` 指定字符，或填写 `tab`、`comma`、`semicolon`、`pipe`、`space`。如果第一行就是数据，加 `-H`，再按列号引用字段。

```bash
vitab "my results.csv"
printf 'A|12\nB|25\n' | vitab -H -d pipe --filter '$2 >= 20' --no-tui
```

双引号默认用来包住含分隔符的值。如果引号本来就是内容，用 `--no-quote` 关闭这项处理，也可以用 `--quote` 指定另一个 ASCII 引号字符。

### Excel 工作表

```bash
vitab "$book" --list-sheets
vitab "$book" --sheet 1
```

一个工作簿有多张表时，用 `--sheet '工作表名'` 直接打开某张表，也可以加 `--pick-sheet` 在启动时选表。进入 ViTab 后，按 `gs` 或输入 `:sheet` 可以打开选择器，也可以直接运行 `:sheet 2`。序号从 1 开始。切表会重置视图、撤销记录和默认保存位置。先导出当前视图，或用 `:sheet! 2` 放弃改动并切表。

文本输入上限适用于分隔文件及其解压后的内容。读取 Excel 时，显式设置有限的 `--max-bytes` 或 `VITAB_MAX_BYTES` 会报错。

### 查看其他命令的输出

ViTab 能读取一些用空格对齐的命令输出。例如查看 `ps aux` 时，用 `gc` 跳到 `%MEM` 列，按 `S` 就能把内存占用百分比较高的进程排在前面。

```bash
ps aux | vitab
ls -l | vitab
```

如果把 ViTab 的输出接到下一个命令，通常会直接输出表格。需要明确选择文本输出时，加 `--no-tui`。

### 文件说明和列标题

输入 `:header` 或 `:meta` 查看文件开头的说明，例如 VCF 的字段定义、GFF 指令、BED 的 track 行和普通文本开头的注释。打开面板后，用 `/` 查找，按 `R` 切换原始行和键值视图。按 `y` 复制当前值或原始行，按 `Y` 复制全部原始行。

有表头时，从第一条数据按 **↑** 可以移到列标题。在标题上按 Enter 查看统计，按 `s` 或 `S` 排序，按 `y` 复制列名，按 `x` 隐藏该列。如果上方还有文件说明条，再按 **↑**，按 Enter 可打开说明。按 **↓** 可以逐级回到数据行。

普通表格中，在数据行、表头或文件说明条按 Enter，面板会立即显示另外两种角色。按 Tab 在两个角色和内容之间循环，按 Enter 应用选中的角色。行详情中用 ← / → 或 `[` / `]` 查看相邻记录。由表头打开的统计面板中，用 `t` 切换直方图和频数。按 Esc 关闭面板时，底表光标留在原处。

- **Use as header** 将本行设为唯一表头。源文件中本行之前的记录（包括旧表头）都归入元信息，之后的记录都是数据。
- **Use as metadata** 将本行及上方设为元信息，下方是数据。
- **Use as data** 从本行开始显示数据，上方是元信息。

转换按文件原始行序执行。按 `u` 撤销。普通表格导出包含表头（如有）和选中的数据。

## 终端交互

### 在 Vim 里编辑表格

要修改少数单元格，先试试[查找替换](#在可见单元格里查找替换)。需要直接改写多个值或调整一块区域的形状时，可以把选区交给 Vim。

按 F2，或输入 `:vi` 或 `:vim`，把当前可见视图送进 Vim。临时文件包含筛选后的可见行和列，沿用显示顺序，有表头时也包含表头。`:vim --all` 打开当前完整表缓冲区，按原顺序包含隐藏的行列。`:vim --view` 显式指定默认的视图范围。两种范围保存返回后，都会用结果替换当前窗格的整张表。`:vi +12` 可从临时文件的第 12 个物理行开始。

要局部编辑，在常规表格视图中选好单元格、行或列，再按 F2，或运行 `:'<,'>vim`。也可以用 `:2,5vim` 指定行。Vim 打开选区中的数据单元格，返回时按最初的选区位置写入。结果变大时，在选区下方、右方插入所需的整行或整列，周围数据随之平移。结果变小时，原选区内未覆盖的单元格清空。

在 Vim 中按 F2 或用 `:wq` 保存返回。保存前用 `:q!` 可放弃编辑。ViTab 把最后一次保存的结果记作一步历史，内容未变时不增加记录。按 `u` 恢复编辑前的表和视图，按 `Ctrl+r` 重做。导入失败时，ViTab 会显示临时文件的恢复路径。

该命令适用于采用标准双引号规则的普通 TSV 和 CSV，调用 PATH 里的 `vim`。比较模式下只编辑当前窗格。文件说明保留在 ViTab 中。需要写出结果时，用 ViTab 原有的保存命令。

### 找到一个值，再筛出对应的行

光标停在数据格时，按 `/` 搜索所有可见单元格，按 `g/` 搜索整行。默认高亮搜索范围内所有命中的文字。输入内容后按 Enter 跳到命中处，再用 `n`、`N` 前后查找。按 Esc 或输入 `:nohlsearch`（可简写为 `:noh` 或 `:nohls`）清除高亮，再按 `n` 或 `N` 会重新显示高亮。搜索支持正则表达式，全部用小写字母时忽略大小写。在搜索输入框按 ↑，再用 ← / → 选择当前列、所有可见单元格或整行，按 Enter 或 ↓ 确认。按 ↓ 查看最近搜索。光标在行尾时，按 Tab 补全表值，按 → 接受可见的灰字建议。整行把可见列用制表符连起来，可匹配跨列的 `soma.*homo`。在筛选表达式里写成 `$* ~ /soma.*homo/i`。要精确查找当前格的值，可以直接按 `*` 或 `#`。

搜索后，按 `g=` 保留命中的行，或按 `g!` 排除。还在输入搜索词时，可以用 `Ctrl+s` 或 `Ctrl+x` 直接做这两件事。要按当前格的值精确筛选，按 `=` 保留同值，按 `!` 排除同值。在数值格上按 `>` 或 `<` 会打开可编辑的阈值条件，初始条件分别是大于等于和小于等于。

也可以直接按模式筛选所有可见列。用 `:g/DMAP1/` 保留命中的行，用 `:v/DMAP1/` 排除命中的行。

### 在可见单元格里查找替换

在 BED 表里选中 `chrom` 列，按 `v`，用 `j` 扩展到要处理的行，再输入 `:s/^chr\([0-9]\+\)$/\1/gc`。按下 `:` 时 ViTab 会自动插入 `'<,'>`。确认窗口会跳到每处命中，显示行号、列名和替换预览。这个例子会把选区里的 `chr1` 改成 `1`，`chrX` 和未选中的列照原样保留。

| 命令 | 范围 |
| --- | --- |
| `:s/旧值/新值/` | 当前数据行 |
| `:%s/旧值/新值/gc` | 当前视图中的所有可见数据行 |
| `:3,8s/旧值/新值/gc` | 当前视图中第 3–8 行，两端都包含 |
| `:.,$s/旧值/新值/gc` | 从当前行到最后一个可见数据行 |
| `:.,.+2s/旧值/新值/gc` | 当前行及后面两个可见数据行 |
| 用 `V`、`v` 或 `Ctrl+v` 选择后按 `:` | 选中的行、矩形单元格或整列 |

输入模式时，ViTab 会在替换范围内实时高亮匹配，并显示命中数或模式错误。按 `Esc` 回到原来的表格位置，按 Enter 才执行命令。

省略 `g` 时，每行只处理第一处匹配。加 `g` 会处理该行所有目标单元格里的全部匹配。加 `c` 逐处确认，`y` 替换，`n` 跳过，`a` 替换当前和剩余匹配，`l` 替换当前这一处后结束，`q` 或 `Esc` 停下并保留已确认的修改，`Ctrl+C` 放弃这一轮。整条命令按一次 `u` 撤销，`Ctrl+r` 重做。

显式输入的替换模式采用 Vim 语法。用 `\(...\)` 捕获，`\|` 表示或，`\+` 表示一次或多次，`\V` 按字面匹配。替换里用 `\1` 引用第一组，用 `&` 引用整处匹配。加 `i` 忽略大小写，加 `I` 区分大小写。空替换会删除匹配文字。路径里有很多斜杠时可换分隔符，例如 `:%s#/old/run/#/new/run/#gc`。用 `\v` 启用已支持的 very magic 写法，例如 `:s/\v^chr([0-9]+)$/\1/gc`。

用 `/pattern` 核对目标，再用 `:%s//新值/gn` 查看匹配次数、单元格数和行数。把 `n` 改成 `c` 就能逐处确认。空模式复用最近的逐格搜索或替换模式及其匹配规则。这条替换命令的范围决定实际访问哪些单元格。

替换作用于筛选、排序和选列后的可见原始字段。表头、隐藏行列和 `:unpack` 生成列不参与匹配。要改动已经用于提取的源字段，可以在提取前替换，再重新提取。用 `:w cleaned.tsv` 导出时，如果编辑的单元格仍在视图之外，ViTab 会提示剩余修改并保留退出保护。被筛掉的行可以用 `:clear` 恢复，隐藏列可用 `_` 找回。要保存本轮单元格编辑并解除退出提醒，请导出覆盖这些改动的 TSV 或 CSV 视图。

### 只留下要看的列

按 `C` 打开选列器，当前可见的列已经选中。如果要从头选，在查询框为空时按 `Ctrl+u` 清空。输入列名并按 Tab 加入。例如依次加入 `type`、`seqid`、`start`、`end`、`strand`。按 Enter 应用选中的顺序。也可以按 `Ctrl+l` 切到勾选清单。

只想隐藏一列时，将光标放到该列，按 `x`。按 `s` 或 `S` 升序或降序，再按一次同样的键取消排序。`:clean` 隐藏当前行中整列都为空或缺失的列，保留有值的常量列，并在状态栏列出隐藏的列。所有可见列都缺失时保留第一列，当前视图没有数据行时保留全部列。按 `u` 撤销，按 `Ctrl+r` 重做。
在某列按 `+`，可以清除只针对这一列的筛选。涉及其他列的复合条件继续生效。按 `_` 打开隐藏列列表，用空格选中要恢复的列，再按 Enter 恢复到隐藏前的位置。隐藏后如果重新排过列，恢复时会放到右侧。两种操作都可以按 `u` 撤销。


### 读详情和并排对比

重新打开示例工作簿，输入下面的命令。以 `:` 开头的命令都在 ViTab 里输入，按 Enter 执行。

```text
:filter $type == "gene"
```

前两行是同一参考序列 `NC_000001.11` 上的 **DMAP1** 和 **NRAS**。

1. 在第一行按 Enter 打开详情，输入 `/DMAP1` 查找。用 `j`、`k` 在字段间移动，用 `J`、`K` 滚动长值。空格可切换是否显示缺失字段。
2. 按 `q` 回表格。在第一行按 `V`，按 `j` 把选区扩到第二行，再按 Enter 并排对比。
3. 按 `d` 只看差异，按 `e` 展开或收起键值字段。

对比不相邻的记录时，可以用空格给每行加书签，再对可见的 2–6 行运行 `:cmp`。用 `]m`、`[m` 在书签之间跳转。行号和计数以当前视图为准。核对 GFF 坐标时，把 `seqid` 和链方向一起看。

### 看频数，再打开对应的记录

重新打开工作簿，用 `gc` 跳到 `type`，按 `K`。频数表里有六种特征。输入 `/exon` 并按 Enter 定位到外显子项，再按一次 Enter，打开对应的 **2,811 条记录**。按 `q` 返回。要一起打开几项，可先在频数表里用空格多选。

在数值列上按 `K` 可查看分布。频数和分箱都可用时，按 Tab 切换。运行 `:group seqid start:min,end:max`，可按参考序列查看行数和坐标范围。选中一组后按 Enter 打开该组的记录。支持 `mean`、`median`、`min`、`max`、`sum` 聚合。这里计数的是记录行。要数基因特征，先筛出 `type == "gene"` 的行。

## 写筛选条件

按 `F` 打开筛选编辑器。规则为空时可以直接输入。已有规则时，按 `i` 编辑选中的规则，或按 `o` 在下面新增一条。按 `Ctrl+s` 应用。也可以直接在命令栏输入一条表达式。

```text
:filter $type == "gene" && $strand == "+"
```

Tab 补全当前输入，方向键挑选候选项。按 Enter 插入候选后，仍留在命令栏，命令填好后再按 Enter 执行。编辑文字时，可以用 `Ctrl+w` 删除前一个词或一段标点。终端支持时，`Alt+Backspace` 也能这样用。在 `:` 提示符按 `Ctrl+r` 可查找以前输入的命令。

| 要表达的条件 | 写法 |
| --- | --- |
| 引用列名，或带空格的列名 | `$type`、`${Read count}` |
| 第一列或最后一列 | `$1`、`$NF`，以可见列为准 |
| 精确匹配或比较数值 | `$type == "gene"`、`$start >= 100`、`$end > $start` |
| 包含子串或匹配正则 | `$attributes contains "DMAP1"`、`$type ~ /^gene$/i` |
| 查整行的任意可见格 | `$0 contains "DMAP1"` |
| 判断缺失值 | `is_na($score)` |
| 判断某个键是否有对应的值 | `has_kv($attributes, "gene", "DMAP1")` |
| 组合条件 | `&&`、`\|\|`、`!` 表示且、或、取反。可用括号分组 |

文字值用双引号，数值比较时直接写数字。在 Shell 里，用单引号包住整条表达式，`$` 开头的列引用就能原样传给 ViTab。原生生信表中的 `.` 是缺失值。对于普通表格，`is_na` 也能识别空值、`NA`、`NaN` 等常用标记。

顺序比较和数值排序会精确保留有符号 128 位范围内的整数值。其余有限数使用双精度。

在表格里按 `q`，每次撤去一层筛选或下钻。`:clear` 可以清除当前能编辑的筛选。`:unpack` 等操作之前的筛选可能已固定在前置步骤里。要回到当时的视图，可以用 `u` 撤销对应的操作。

### 用另一个文件里的名单筛选

用 `in` 或 `==` 按完整值匹配名单，用 `not in` 或 `!=` 排除完整匹配项。要按子串匹配或排除，用 `contains` 或 `not contains`。

TSV/CSV 名单保留字段解码后的空格。逐行纯文本名单会去掉两端空白。

| 要用的名单列 | 写法 |
| --- | --- |
| 文本名单的第一列或最后一列 | `@examples/genelist.txt:$1` 或 `@examples/genelist.txt:$NF` |
| 按列名选择 | `@panel.tsv:$gene` 或 `@panel.tsv:${Gene Name}` |
| Excel 工作表中的列 | `@panel.xlsx#2:$gene` 或 `@panel.xlsx#"Panel A":$gene` |
| 文件名里有空格 | `@"lists/my panel.tsv":$gene` |

记得写冒号后的 `$`。输入筛选条件时，用 `@` 浏览路径，在受支持的工作簿路径后用 `#` 选表，输入 `:` 查看候选列。对当前列可直接用 `:in @examples/genelist.txt:$1` 匹配名单，用 `:notin` 排除。

## 把字段提取成列

GFF 的 `attributes`、VCF 的 `INFO` 往往在一格里放了很多字段。提取为单独的列后，可以分别查看、筛选或导出。在示例工作簿里先筛出基因行，输入 `:unpack +attributes:` 就能看到候选键及示例值。把命令写完整，再按 Enter 添加两列。

```text
:unpack +attributes:gene,gene_biotype
```

前面的 `+` 会保留原 `attributes` 列。去掉 `+`，提取的列就会在视图中替换原列。同一个键提取过后，再运行会复用已有的列，隐藏过的列也会重新显示。选列器和行详情会标出提取列的来源。如果键名已被另一列占用，新列会用类似 `gene@attributes` 的名称。在筛选里可以用 `${gene@attributes}` 引用它。

ViTab 能识别常见的键值写法。如果用逗号分开各项、用冒号隔开键和值，可以给这一步加 `-s ',:'`。两个字符依次是项之间的分隔符和键值之间的分隔符。

```bash
printf 'gene\trefs\nDMAP1\tGeneID:55929,HGNC:18291\n' |
  vitab -d tab --unpack -s ',:' +refs:GeneID --cut gene,GeneID --no-tui
```

如果键名写错，ViTab 会在找到近似名称时给出建议。如果这个键只出现在筛选掉的行里，ViTab 会提示当前视图中匹配数为 0。

## BED 与 VCF

### BED 基因区间

[BED6 示例](examples/GRCh38.p14_genes.example.bed)包含从[随附的 GRCh38.p14 GFF](examples/GRCh38.p14_genomic.gff.example.gz)提取的六条基因区间。名称取自 GFF 的 `Name` 字段，分数统一填 0。转换时起点减 1，终点保持原值。BED 坐标**从 0 起算，终点不包含在区间内**。GFF 坐标从 1 起算，两端均包含。 [UCSC BED 格式说明](https://genome.ucsc.edu/FAQ/FAQformat.html#format1)

ViTab 会给无表头的 BED 补上标准列名。下面选出参考序列 `NC_000001.11` 上的三条基因记录，再按起点排序。

```bash
bed=examples/GRCh38.p14_genes.example.bed
vitab "$bed" \
  --filter '$chrom == "NC_000001.11"' \
  --cut name,chromStart,chromEnd,strand --sort chromStart:n --no-tui
```

要查询这条序列上和半开区间 `[114700000, 114710000)` 相交的基因，可以比较区间两端。下面第一条 ViTab 命令会把 **NRAS** 导出为 TSV。下一条把 BED 的 `name` 列当作名单，从工作簿里匹配这六条基因。

```bash
mkdir -p vitab-output
vitab "$bed" \
  --filter '$chrom == "NC_000001.11" && $chromStart < 114710000 && $chromEnd > 114700000' \
  --cut chrom,chromStart,chromEnd,name,strand -o vitab-output/overlaps.tsv

vitab "$book" --filter '$type == "gene"' --unpack attributes:gene \
  --filter '$gene in @examples/GRCh38.p14_genes.example.bed:$name' \
  --cut gene,seqid,start,end --no-tui
```

### 在 ViTab 中处理 BED

| 命令 | 结果 |
| --- | --- |
| `:bed len` 或 `:bed length` | 在最后加上 `length_bp` |
| `:bed stats` | 查看记录数、逐行长度合计、去重覆盖和零长度记录数 |
| `:bed check --genome hg38.fa.fai` | 检查坐标、参考序列名及长度，也可使用 `chrom.sizes` |
| `:bed merge` | 将 BED3–6 中重叠或相接的区间合为 BED3 |
| `:bed extend 100 --genome hg38.fa.fai` | 将 BED3–6 区间向两侧各延伸 100 bp |
| `:bed write result.bed` | 将选定记录写成原生 BED |

默认使用当前筛选后的行。`:.bed extend 100` 只处理光标所在行，并打开该行的派生结果。省略 `--genome` 时，起点最低截到 0，状态栏会提示染色体末端未校验。按 `u` 撤销，按 `Ctrl+r` 重做。BED12 的长度和覆盖按区间外跨度计算。`:w result.tsv` 可导出带表头及计算列的当前视图。

### SAM 比对记录

打开 `vitab sample.sam`，或用 samtools 从已索引 BAM 中提取一段 SAM。

```bash
samtools view -h sample.bam chr1:100000-110000 | vitab --tui
```

用 `:header` 查看 SAM 头部。行详情会解释 FLAG。用 `:sam flag mapped primary !duplicate` 保留已比对、主比对且未标记为重复的记录。用 `:sam stats` 汇总当前记录，MAPQ 255 单独计为不可用。用 `:unpack +tags:NM,RG,AS` 展开可选标签。

`:sam write subset.sam` 保留 SAM 头部及选中记录的原始字段和顺序。用 `:w review.tsv` 导出当前视图和展开后的标签列。

### VCF 变异记录

[合成 VCF 示例](examples/synthetic-variants.example.vcf)包含六条虚构的变异记录和两个示例样本。设置下面的 `vcf` 变量后，用 `vitab "$vcf"` 打开。ViTab 将表头 `#CHROM` 显示为 `CHROM`。输入 `:header` 可查看字段定义。有定义时，行详情会显示 `INFO` 键或 `FILTER` 值的说明。

先保留通过筛选的记录，再从 `INFO` 列提取测序深度 `DP` 和替代等位基因频率 `AF`，按两个数值条件筛选。结果是 **demo1:105** 和 **demo2:115**。

```bash
vcf=examples/synthetic-variants.example.vcf
vitab "$vcf" \
  --filter '$FILTER == "PASS"' --unpack +INFO:DP,AF \
  --filter '$DP >= 30 && $AF >= 0.10' \
  --cut CHROM,POS,REF,ALT,DP,AF --sort CHROM,POS:n --no-tui
```

下面三个例子分别提取样本 `DEMO_A` 的基因型 `GT`，查找带 `DB` 标记的记录，以及查看缺失质量值的记录。ViTab 根据每行的 `FORMAT` 字段解析样本列。

```bash
vitab "$vcf" --unpack +DEMO_A:GT --cut CHROM,POS,DEMO_A,GT --no-tui
vitab "$vcf" --filter 'has_kv($INFO, "DB", "true")' --cut CHROM,POS,ID --no-tui
vitab "$vcf" --filter 'is_na($QUAL)' --cut CHROM,POS,QUAL,DEMO_A,DEMO_B --no-tui
```

### 直接筛选并导出 VCF

输入 `:vcf filter` 可打开筛选预览，也可以在命令后填入表达式。在预览里按 Enter 应用。下面的条件保留至少有一个样本同时满足非参考基因型、深度和基因型质量门槛的位点。

```text
:vcf filter FILTER == "PASS" && any_sample(FMT/GT == "alt" && FMT/DP >= 10 && FMT/GQ >= 20)
```

用 `sample("DEMO_A", FMT/GT == "alt")` 可指定样本。通过 `INFO/DP` 直接读取位点深度。对 `INFO/AF` 等数组字段，填写从 0 起算的下标或 `[*]`。组合多个等位基因数组条件时使用同一个明确的下标。缺失数值经比较或取反仍为未知，可用 `is_na(INFO/DP)` 查出。样本条件里的 `FMT/GT == "missing"` 匹配缺失和部分缺失的基因型。

CLI 使用相同表达式，`:cli` 可以生成重放命令。

```bash
vitab "$vcf" --vcf-filter 'FILTER == "PASS" && INFO/DP >= 30 && INFO/AF[*] >= 0.10' \
  --cut CHROM,POS,ID --no-tui
```

`:vcf write subset.vcf` 保留完整 VCF 头、原始记录和全部样本。选中记录有单元格替换时，先撤销该编辑再写出原生 VCF。用 `:w review.tsv` 可导出当前可见的列和计算值。

## 比较两个文件

在终端里用 `vitdiff` 比较两个文件。用[快速上手](#搜索编辑并另存一张小表)里生成的两份 CSV 试一下。按 `id` 配对后，可以看到订单 `A01` 的状态变化。

```bash
vitdiff --key id vitab-output/orders.csv vitab-output/orders-reviewed.csv
```

如果当前只装了 `vitab`，将命令中的 `vitdiff` 换成 `vitab --diff` 即可。通过 Cargo 安装到默认位置时，运行一次 `ln -s vitab ~/.cargo/bin/vitdiff` 就能使用短命令。已有的 `vitabdiff` 链接可以继续使用。

终端命令默认左右分屏，加 `-o` 切成上下分屏。用 `--key id` 按唯一列对齐，复合键可重复传入 `--key`。在 ViTab 里用 `:diffsplit other.tsv` 上下对照，用 `:vertical diffsplit other.tsv` 左右对照。

| 任务 | 按键或命令 |
| --- | --- |
| 找到变化 | `]c` / `[c` 跳到下一处或上一处差异，`:diffonly` 列出差异。 |
| 查看一行的差异 | 在差异行按 Enter 打开 **Row differences**，直接定位到第一个变化字段。用 `Ctrl+f` / `Ctrl+b` 翻整页，`Ctrl+d` / `Ctrl+u` 翻半页，在字段上按 Enter 查看完整值。`:diffdetail` 也可查看当前配对记录。 |
| 核对列、表头或文件说明 | `:diffcolumns` 查看列对应关系和表头，`:diffmeta` 查看文件说明的差异。按 `g` 再按 Enter 可打开普通行详情，重新指定表头或文件说明。 |
| 切换窗格或排列方向 | 按 `Ctrl+w` 后按 `w` 切换窗格，按 `H` 改为左右，按 `K` 改为上下。 |

有变化的单元格最醒目，差异行和列标题标出变化的位置，中间的分隔线标明文件边界。用 `-` 隐藏列、`dd` 隐藏行、`u` 撤销，操作只应用于当前窗格。换列时，对侧也会显示对应列。顺序允许对齐时，缺少的行列用空白占位。长文本换行、固定列或转置可能限制对齐效果。

当前窗格没有未保存改动时，用 `:q` 或按 Ctrl+w 再按 `q` 或 `c` 关闭它。`:q!` 和 `ZQ` 放弃当前窗格的改动并关闭它，`:wq` 保存后关闭它。留下的窗格占满终端并保留自己的改动。全部保存后用 `:qa` 退出整个会话，用 `:qa!` 放弃所有窗格的改动并退出。

从终端打开对比时，每个差异块前后保留 6 条记录，更远的相同行折成一条带计数的提示。在提示行按 `zo` 展开。要折回去，把光标移到展开区内任意一行，再按 `zc`。用 `za` 切换当前折叠，用 `zi` 暂停或恢复整个比较的折叠。按 `gg` 回到顶部时，折叠状态会保留。写出文件时仍使用当前表格的完整视图。

在对齐的窗格里，`j` 和 `k` 到可见区域边缘才开始滚动，一段折叠内容算一个屏幕行。每个窗格有独立的跳转历史。确认搜索、按行号定位或跳到差异后，按 Ctrl+o 返回，按 Ctrl+i 或在普通模式按 Tab 前进。

重定向输出或加 `--no-tui` 时，`vitdiff` 输出 JSON Lines。退出码 0 表示相同、1 表示有差异、2 表示出错。

默认按实际记录内容对齐，行内字段按物理位置比较。表头也是参与匹配的一条记录，空列名或重名照常打开。列换了位置时，变化会反映在这些位置的值上。发现表头识别有误时，可选中正确的记录，按 `g` 再按 Enter，然后用 Tab 选择设为表头。需要优先按唯一列名对齐时，用 `--columns name`。用 `:diffmeta` 查看文件说明的差异。只有文件说明变化时，JSON Lines 仍会输出 `metadata` 记录并返回退出码 1。

## 移除行列并重复编辑

按 `dd` 移除当前行，按 `3dd` 从光标开始移除三条可见行。按 `x` 移除当前列。按 `V` 选整行，或按 `Ctrl+v` 选整列，再按 `d` 移除所选行列。按 `v` 选矩形区可以复制或导出单元格。

在表格正文按 `.`，从当前光标位置重复上一次编辑。`3dd` 后按 `.` 会再移除三行，`2.` 把数量改为两行。按 `x` 移除列后，`.` 就会重复移除列。搜索、筛选和排序会保留上次编辑，切换工作表会清空它。比较时，每个窗格记住各自的上一次编辑。按 `u` 撤销每次移除，也可以用 `_` 选择要恢复的列。用 `:w result.tsv` 导出结果。

## 导出

普通文本表格在未转置时，用 `:w` 或 `:saveas` 保存完整视图，TSV、CSV 及其 gzip 文件会在表头和数据前保留文件说明行。可能被识别成表格内容的说明行会补上注释前缀。指定行范围、选区或书签的导出只写对应的表格内容。

导出使用当前视图的行、列和顺序。想保留原件或较早的结果时，另取一个文件名。先在 Shell 里运行 `mkdir -p vitab-output`，再回到 ViTab 输入表中的命令。

另存时，`.csv` 和 `.tsv` 决定输出分隔符，后面加 `.gz` 也一样。其他文本文件名沿用输入分隔符。写回原文件时保留实际读入的分隔符。用 `:w -t view.txt` 可指定 Tab，用 `:w -d ';' view.csv` 可指定分号，`:w -d '\t' view.txt` 也会写出 Tab。用 `:saveas` 设定保存目标后，后续保存会沿用该目标的分隔符。

| 任务 | 命令 |
| --- | --- |
| 导出 TSV、CSV 或 gzip 压缩文本 | `:w vitab-output/view.tsv`、`:w vitab-output/view.csv`、`:w vitab-output/view.tsv.gz` |
| 只导出可见的第 1–5 行 | `:1,5w vitab-output/first-five.tsv` |
| 导出仍可见的书签行 | `:mw vitab-output/bookmarks.tsv` |
| 复制 Markdown 表格，或一并保存 | `:tomd` 或 `:tomd vitab-output/view.md` |
| 导出只有数据的 Excel 工作表 | `:w! vitab-output/view.xlsx` |
| 指定后续默认的保存位置 | `:saveas vitab-output/view.tsv`，以后可用 `:w` 或 `:wq` |

按 `V` 选中行，或按 `Ctrl+v` 选中列，然后用 `:'<,'>w` 加文件名导出选区。在选区里按 `:` 时，会自动带上表示选区的范围标记。按 `y` 或 `Y` 复制选区，`Y` 会一并复制可用的列标题。剪贴板用不了时，可以导出到文件。

普通 `:w` 会保护已有文件。用 `:saveas` 指定过的目标可以继续写入。确认要替换现有文件时用 `:w!`。Excel 导出只写一张纯数据工作表，公式、样式和其他工作表都不会随结果带出，请另存为新的 `.xlsx`。ViTab 会保护原生生信输入文件。表格视图可导出为 TSV。`:bed write` 和 `:sam write` 分别写出原生 BED 和 SAM。

批量导出用 `-o`，目标文件已存在时可能会被替换。输出路径以 `.md` 或 `.markdown` 结尾时会写成 Markdown，`.xlsx` 会写出纯数据工作簿。

```bash
mkdir -p vitab-output
vitab "$book" --head 5 -o vitab-output/preview.md
vitab "$book" --filter '$type == "gene"' --unpack attributes:gene,gene_biotype \
  --cut gene,seqid,start,end,strand,gene_biotype -o vitab-output/gene-features.xlsx
```

## 可重复的命令行流程

ViTab 按参数出现的顺序处理数据。还要筛选或排序的列，等用完再去掉。下面先从 `attributes` 提取基因名，再匹配[随附的基因名单](examples/genelist.txt)，最后输出 Markdown 表格。这个样例命中 **RET**。

```bash
vitab "$book" --sheet 1 \
  --filter '$type == "gene"' \
  --unpack attributes:gene,gene_biotype,description \
  --filter '$gene in @examples/genelist.txt:$1' \
  --cut gene,seqid,start,end,strand,gene_biotype,description \
  --sort seqid,start:n --pretty --style markdown
```

在交互界面里，如果当前视图可用命令行重现，`:cli` 可以复制对应命令。运行前可以检查生成的操作和路径。如果原始输入来自管道，重放时需要再次提供上游数据。

依赖外部 `@file` 名单的视图使用名单快照。用 `:w` 可保存这样的当前视图。

| 参数 | 用途 |
| --- | --- |
| `--filter EXPR` 或 `-F EXPR` | 保留符合表达式的行，可连续筛选 |
| `--cut SPEC` | 按列名、序号或范围选择并调整列顺序，例如 `2,1,4-6`。加 `--complement` 或 `-v` 排除指定列 |
| `--sort SPEC` | 按一列或多列排序。修饰符 `:n` 按数值排，`:r` 逆序，`:nr` 按数值降序 |
| `--unpack [-s PK] SPEC` | 提取字段中的键。用 `+col:key1,key2` 保留原列 |
| `--clean` | 隐藏当前步骤中整列缺失的列，清理报告走标准错误，表格走标准输出 |
| `--head N`、`--tail N`、`-T` | 取前 N 行、后 N 行，或交换行列 |
| `-d`、`-D`、`-H` | 分别指定输入分隔符、输出分隔符，或声明无表头 |
| `--no-tui`、`--tui`、`-o FILE` | 分别选择文本输出、请求交互界面，或导出后退出。用 `-o -` 输出到 stdout |
| `--pretty`、`--style` | 输出对齐表格，可选 `rounded`、`plain`、`ascii`、`markdown` |
| `--theme`、`--sheet`、`--pick-sheet`、`--list-sheets` | 选择配色或工作表 |
| `--help`、`--version`、`--completions SHELL` | 查看完整参数、版本和构建信息，或生成 Shell 补全 |

只想快速预览几行时，可以运行 `vitab "$book" --cut seqid,type,start --head 5 --no-tui`。下面的小例子可以看出清理的效果。结果保留 `constant`，清理报告列出 `empty`。

```bash
printf 'gene\tempty\tconstant\nDMAP1\tNA\tOK\nNRAS\t\tOK\n' |
  vitab -d tab --clean --no-tui
```

## 快捷键速查

以下按键适用于主表格。打开面板后，可以看底部的按键提示，同一个键在面板里可能有不同用途。

| 任务 | 按键 |
| --- | --- |
| 移动和跳转 | 方向键或 `h/j/k/l`，`gg` / `G` 到首行或末行，`:25` 到可见的第 25 行，`0` / `$` 到首列或末列，`gc` 查找列 |
| 跳转历史 | Ctrl+o 返回，Ctrl+i 或在普通模式按 Tab 前进 |
| 翻页 | `Ctrl+d` / `Ctrl+u` 翻半页，`Ctrl+f` / `Ctrl+b` 翻整页，`zz` 将光标所在行居中 |
| 搜索和筛选 | `/` 或 `g/` 搜索，`n` / `N` 跳到匹配处，`=` / `!` 保留或排除同值，`F` 编辑筛选 |
| 编辑和调整视图 | `dd` 移除行，`x` 移除列，`.` 重复上次编辑，`u` / `Ctrl+r` 撤销或重做，`C` 选列，`s` / `S` 排序 |
| 查看和统计 | Enter 打开行详情，`K` 看列统计，用 `V` 选中 2–6 行后按 Enter 对比 |
| 选择和复制 | `v` 选矩形区，`V` 选行，`Ctrl+v` 选列，空格加书签。`y` 复制格或选区，`Y` 复制整行或带表头的选区 |
| 阅读宽表 | `:pin 1` 固定首列，`:unpin` 取消固定，`:set wrap` 长文本换行，`:set colwidth=40` 调整列宽，`:transpose` 交换行列 |
| 调整显示 | `:set theme=light` 或 `:set theme=dark` 切换配色，`:set nonumber` 隐藏行号，`:set nobar` 隐藏数值条，`:set nosemantic` 关闭字段颜色提示 |
| 求助和退出 | F1 或 `:help` 查找按键和命令，`q` 关闭面板或退一层，`:q` 在视图已保存时退出，`:q!` 或 `ZQ` 放弃改动并退出 |

行详情会展开 JSON 对象和数组供查看，复制时使用原值。按 `h` / `l` 横向浏览长字段，按 `w` 恢复换行。

输入搜索词时，按 `Alt+r` 切换正则或字面匹配，按 `Alt+c` 切换大小写匹配方式。`Esc` 回到搜索前的位置，`Ctrl+C` 取消当前模式。在普通模式快速连按两次 `Ctrl+C` 会放弃视图改动并退出。导出完整可见视图后可以用 `:q` 退出。只导出选区时，其余视图仍受退出保护。

开启 Zsh 补全时，把下面一行放进 Shell 配置中。Bash 用户将 `zsh` 替换成 `bash`。

```bash
eval "$(vitab --completions zsh)"
```

Fish 用户使用这一行。

```fish
vitab --completions fish | source
```

Shell 补全可以提示受支持文本文件和 4 MB 以内 Excel 工作簿的列及键。更大的工作簿可直接在 ViTab 中使用选择器。

## 常见问题

| 遇到什么 | 怎么处理 |
| --- | --- |
| 终端提示找不到 `vitab` | 从仓库安装后，将 Cargo 的可执行文件目录加到 `PATH`，或者编译后直接运行 `./target/release/vitab` |
| 所有内容挤在一列 | 试试 `-d comma`、`-d tab` 或文件实际使用的分隔符 |
| 第一条数据被当成了表头 | 普通文本用 `-H` 重新打开，再用 `$1`、`$2` 等引用列 |
| ViTab 提示列名找不到 | 用 `gc` 或 Tab 核对名称。带空格或标点的列名可以写成 `${Column Name}` |
| 搜索到内容，行数却没变 | 搜索只定位匹配结果。按 `g=` 把最近的搜索变成筛选 |
| 按 `q` 还在 ViTab 里 | `q` 关闭面板、退回一层筛选或下钻。要退出应用，输入 `:q` |
| 用了 `:clear`，较早的筛选还在 | 用 `u` 回到较早的视图，或重新打开原文件再应用所需步骤 |
| 导出时提示文件已存在 | 换个文件名。确认要覆盖时可用 `:w!` 或 `:tomd!` |
| 复制后粘贴不出来 | 先看状态栏反馈。远程终端可能要启用终端剪贴板功能。也可以直接导出到文件 |

ViTab 使用 [MIT 许可证](LICENSE)发布。

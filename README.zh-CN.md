# ViTab

[English](README.md) · [观看离线演示](examples/demos/README.md#简体中文) · [下载 v0.4.0](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.4.0)

**在终端中查看、筛选和编辑表格数据。** 轻量，键盘驱动，为大表而生。

打开 CSV、TSV、Excel 工作簿或压缩的 GFF 文件，查找记录、核对长字段，编辑后把当前视图另存一份。

- **宽表先收窄。** 按 `C` 选出要看的列，按 `F` [试筛选条件](#写筛选条件)。想退回上一步，按 `u`。
- **从统计数回到明细。** 在一列上按 `K` 看[频数或数值分布](#看频数再打开对应的记录)。选中一个值或区间，按 Enter 打开对应的记录。
- **在终端里摸清步骤，回 Shell 再跑一遍。** 如果当前视图可重放，输入 `:cli` 就能复制[对应的命令](#可重复的命令行流程)。检查后可换一份同结构的文件再跑。

[安装并试一张 CSV](#快速上手) · [支持的输入](#打开文件) · [按 ID 比较两个文件](#比较两个文件) · [导出](#导出) · [快捷键速查](#快捷键速查)

在表格里按 `F1` 可以查按键和命令。写筛选条件时，按 Tab 可以用当前表里的列名或值补全输入。

## 快速上手

### 用 Homebrew 安装

在 macOS 和 64 位 Linux（x86_64、ARM64）上，Homebrew 会自动选择对应的程序，同时安装 `vitab`、命令别名 `vitdiff` 和 `vitabdiff`，以及 Shell 补全。

```bash
brew install activationenergy/tap/vitab
```

已安装的用户可运行 `brew update` 和 `brew upgrade vitab`。运行 `vitab --version` 和 `vitdiff --version`，确认两者显示 `0.4.0`。

不用 Homebrew 时，可在[本版下载目录](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab/v0.4.0)获取安装包及 `SHA256SUMS.txt`。macOS 可选 Apple 芯片版（`arm64`）、Intel 版（`x86_64`）或通用版（`universal`）。用 `shasum -a 256 文件名` 核对原始下载文件，再解压运行目录里的 `./vitab`。

### 在 Linux 上直接运行单文件

用 `uname -m` 查看架构，在[下载目录](https://github.com/ActivationEnergy/homebrew-tap/tree/vitab-binaries/vitab)选择版本。显示 `x86_64` 时下载文件名以 `-linux-x86_64` 结尾的文件，显示 `aarch64` 或 `arm64` 时下载以 `-linux-arm64` 结尾的文件。将文件保存为 `vitab`，在下载目录里执行以下命令。

```sh
chmod +x ./vitab
./vitab --version
```

程序采用静态链接，用 `./vitab --diff base.tsv other.tsv` 就可以比较两个文件。需要调用外部 Vim 编辑时，确保 `PATH` 中有 `vim`。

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

五段离线演示涵盖连续选列与筛选、同表记录对比、双窗格文件对比、频数下钻、字段提取和名单匹配。每段都有双语步骤说明，可按进度条上的标记跳转。 [查看演示指南](examples/demos/README.md#简体中文)

状态栏的 `[Original protected]` 表示原工作簿受保护。当前工作表可直接用 `o` / `O` 新增行、`yyp` 复制整行，也可粘贴多行并用 `u` 撤销。用 `:saveas edited.tsv` 保存编辑结果，或用 `:w! edited.xlsx` 导出当前视图的单张数据表。XLSX 导出不保留公式、样式和其他工作表。 [导出方式](#导出)

工作簿使用公开的 GRCh38.p14 参考注释。也可以直接打开随附的[压缩 GFF](examples/GRCh38.p14_genomic.gff.example.gz)，查看同一批记录。 [NCBI GRCh38.p14 参考组装](https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14)

看过示例后，可以试试[并排对比两条记录](#读详情和并排对比)、[从一格里提取多列](#把字段提取成列)，或查看 [BED、SAM 和 VCF 的用法](#bed-与-vcf)。遇到打开、终端或保存问题，可以查[常见问题](#常见问题)。

## 打开文件

文件名有空格时，用引号把路径括起来。普通文本默认用第一行作表头，ViTab 也会按生信文件的格式读取表头。

| 输入 | 支持的格式 |
| --- | --- |
| 分隔文本 | TSV、CSV、自定义分隔符，以及通过管道送入的数据 |
| 电子表格 | `.xlsx`、`.xlsm`、`.xls`、`.xlsb`、`.ods`，可选择工作表。默认构建已包含 Excel 支持 |
| 生信文件 | GFF/GFF3、GTF、VCF、BED、SAM、narrowPeak、broadPeak、bedGraph |
| 压缩文本 | 可直接读取 `.gz`、`.bgz`、`.zst`、`.bz2` 和单流 `.xz` |

### 浏览文件夹和 ZIP

在终端打开目录或 ZIP，先选文件，再进入表格。也可以给第一张表加上 `-H`、`-d`、`--sheet` 或筛选等启动参数。

```bash
vitab .
vitab "my results/"
vitab results.zip
```

在表格里输入 `:Ex`（`:Explore`）回到当前文件所在目录，光标会选中当前文件。用 `:e 路径` 打开另一张表、目录或 ZIP。光标所在单元格存有路径时，按 `gf` 即可打开。按 `Ctrl+o` 和 `Ctrl+i` 在打开的表之间后退和前进。

| 在文件列表中 | 按键 |
| --- | --- |
| 移动、跳到首尾 | `j` / `k`、方向键、`gg` / `G` |
| 打开文件或进入目录、ZIP | Enter、`l` 或 → |
| 返回上级并选中刚才的目录或 ZIP | 选中列表顶部的 `../` 按 Enter，或按 `h`、←、Backspace、`-` |
| 按名称筛选当前目录 | `/` 后输入，↑↓ 选择，Enter 打开，Esc 清除筛选 |
| 显示或隐藏点文件、刷新 | `.`、F5 或 `r` |
| 关闭列表 | `q` 或 Esc。启动时关闭列表会退出 ViTab |

ZIP 中的相对路径由 `gf` 和 `Ctrl+x Ctrl+f` 按包内目录解析。ViTab 只解压选中的文件到临时位置。可以像平常一样编辑，用 `:saveas edited.tsv` 另存，此后 `:w` 更新副本。原 ZIP 保持不变，`:w!` 也不能将表格写回压缩包。

浏览器支持未加密的存储和 Deflate 条目，可进入包内子目录。嵌套 ZIP 需要先单独解压。批处理和 `:cli` 请使用独立表格文件。

### 分隔符和表头

打开普通文本时，ViTab 会采样完整记录，探测制表符、逗号、分号或竖线。样本不足以判断时，先按后缀选择，再以制表符为默认。也可以用 `-d` 指定字符，或填写 `tab`、`comma`、`semicolon`、`pipe`、`space`。如果第一行就是数据，加 `-H`，再按列号引用字段。

```bash
vitab "my results.csv"
printf 'A|12\nB|25\n' | vitab -H -d pipe --filter '$2 >= 20' --no-tui
```

双引号默认用来包住含分隔符的值。如果引号本来就是内容，用 `--no-quote` 关闭这项处理，也可以用 `--quote` 指定另一个 ASCII 引号字符。如需显式覆盖自动识别，可在命令行传入 `--filetype <auto|sam|tsv|csv>`，或在交互界面运行 `:set filetype=<...>`（简写 `:set ft=<...>`）。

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

有表头时，从第一条数据按 ↑ 移到列标题。Enter 查看统计，`s` / `S` 排序，`y` 复制列名，`-` 隐藏该列。再按 ↑ 可到文件说明，按 ↓ 回到数据。

普通表格中，在数据行、表头或文件说明条按 Enter，面板会显示可用的角色。按 Tab 选择角色，按 Enter 应用。行详情中用 ← / → 或 `[` / `]` 查看相邻记录。由表头打开的统计面板中，用 `t` 切换直方图和频数。按 Esc 关闭面板时，底表光标留在原处。

文件说明被误认成表头时，如果要保留这条说明，直接在真正的列名行按 Enter → Tab → Enter，选择 **Use as header**。如果已经用 `dd` 删掉误认的表头，`$1`、`$2` 是临时列号。在源文件顺序的第一条数据上用同样的按键即可设为表头。已删除的内容不会重新出现在文件说明里。按一次 `u` 撤销设表头，再按一次撤销删除。

- **Use as header** 将本行设为唯一表头。源文件中本行之前的记录（包括旧表头）都归入元信息，之后的记录都是数据。
- **Use as metadata** 将本行及上方设为元信息，下方是数据。
- **Use as data** 从本行开始显示数据，上方是元信息。

转换按文件原始行序执行。确认前留意预告，转换生成的文件说明可能包含被筛掉的记录和隐藏字段。若会重新带出已移除的记录，ViTab 会阻止转换。要保留删除结果，请将需要的记录导出到新文件，重新打开后再转换。按 `u` 可撤销已完成的转换。

如果转换会把新录入的记录或改过的单元格移出正文，ViTab 会在无法保留这些值时停止。先恢复需要的行列，执行 `:saveas complete.tsv`。如果仍提示记录有修改，请重新打开保存的副本再转换。用 `:diffself` 查看与保存基线的差异，用 `:diffself opened` 对照打开时的表。即使文字相同，表头变为正文等角色变化也会单独显示。

普通表格里，表头按 `cw` 重命名，Tab 或 Shift+Tab 切换字段。未输入就切列或按 Esc 会保留原名。输入后按 Esc 提交。表头 `dd` 移除表头，文件说明栏 `dd` 删除全部说明，两处都不接受数量前缀。只删一条说明时，先按 Enter 再按 `dd`。

表头 `Y`、说明详情的 `y` / `Y` 和纯结构选区复制供外部粘贴。混合选区复制时，表内 `p` 只粘贴正文。`V` 选中说明、表头和记录后，`d` 或 `x` 一次移除所选内容，按一次 `u` 可恢复。使用替换、`:mutate` 或 Vim 编辑选区时，请只选正文。

## 终端交互

输入 `:` 命令时，`Tab` 补全或轮换上方候选。要接受行尾灰字，按 `Ctrl+E`（提示栏显示为 `^E`）或 `→`。只接受下一个词可按 `Alt+F` 或 `Alt+→`。若灰字来自命令历史，`Tab` 也能接受整条建议。用 ↑↓ 选中候选后，按 Tab 或 Enter 填入，再按 Enter 执行。

输入冒号命令时，红色下划线标出可确定的错误，提示区给出原因。例如 `:filter $score = 10` 中的 `=` 需要改成 `==`。命令前缀和未完成的表达式可以继续输入。筛选和选列窗口也会标出输入错误。用 `/` 或 `?` 搜索时，黄色下划线表示正则表达式无效，当前按字面文本搜索。

### 找到一个值，再筛出对应的行

按 `/` 向前查找，按 `?` 反向查找。默认从光标位置开始，在文件说明行、可见列的表头和正文单元格之间循环。每个匹配的说明行、列名或单元格计一次。按 Enter 确认位置，用 `n` 继续、`N` 反向。命中说明行时，顶部显示原文和行号，再按 Enter 可查看该行详情。只想查正文整行时用 `g/` 或 `g?`。

按 Esc 或输入 `:nohlsearch`（可简写为 `:noh` 或 `:nohls`）清除高亮，再按 `n` 或 `N` 会重新显示高亮。搜索支持正则表达式，全部用小写字母时忽略大小写。在搜索输入框按 ↑，再用 ← / → 选择当前列、全部内容或整行，按 Enter 或 ↓ 确认。按 ↓ 查看最近搜索。光标在行尾时，按 Tab 补全表值，按 → 接受可见的灰字建议。整行把可见列用制表符连起来，可匹配跨列的 `soma.*homo`。在筛选表达式里写成 `$* ~ /soma.*homo/i`。要精确查找当前格的值，可以直接按 `*` 或 `#`。

在普通表格中搜索单个字段后，调整列序、改列名或转置，`g=`、`g!` 和 `gF` 仍使用原字段。原字段隐藏时可按 `_` 恢复。若已被替换，请重新搜索。转置后屏幕上的一列代表一条记录，沿这列发起的搜索可用于浏览。要按一个字段筛选，请先转回普通表格再搜索。

筛选只检查正文，列名和文件说明中的命中不会让记录入选。搜索后，按 `g=` 保留命中的行，或按 `g!` 排除。还在输入搜索词时，可以用 `Ctrl+s` 或 `Ctrl+x` 直接做这两件事。要按当前格的值精确筛选，按 `=` 保留同值，按 `!` 排除同值。在数值格上按 `>` 或 `<` 会打开可编辑的阈值条件，初始条件分别是大于等于和小于等于。

也可以直接按模式筛选所有可见列。用 `:g/DMAP1/` 保留命中的行，用 `:v/DMAP1/` 排除命中的行。

### 只留下要看的列

在普通表格的正文或列标题上，按 `Shift+空格` 固定从首列到光标所在列。在固定区最右列再按一次，取消全部固定。移到其他列再按，固定边界跟着移动。也可以依次按 `g` 和空格。部分终端无法区分两种空格，此时请用 `g` 再按空格，普通空格仍用于标记行。转置视图单独记住固定边界。有字段名时，第一列字段名计入固定列数。`:unpin` 解除手动固定，仍保留字段名。

`:pin 5` 固定前 5 个可见列，`:unpin 2` 从固定区右端解除 2 列，保留前 3 列。`:pin` 默认固定到当前列，`:unpin` 解除全部。按 `u` 撤销，`Ctrl+r` 重做。转置后若有表头，字段名仍会自动固定。空格标记对应的原始记录。

按 `C` 打开选列器，当前可见的列已经选中。要从头选，在搜索框为空时按 `Ctrl+u` 清空已选列。输入部分列名，用 ↑ / ↓ 移动，按 Tab 加入当前列。搜索词会反显，标题变为 `[MULTI]`，光标移到下一条未选候选。再按 Tab 就能连选。例如搜索 `date` 命中三列时，按三次 Tab 选择全部，按 Tab、↓、Tab 则选择第一和第三列。

连选时按空格切换勾选，`Ctrl+z` 撤销上次选择，Enter 只应用已勾选的列。直接打字或粘贴会替换反显的搜索词。按 → 回到词尾继续编辑，输入状态下空格可以作为列名的一部分。Esc 清空搜索并保留已选列，`Ctrl+l` 切到勾选清单。

按 `-` 隐藏一列。隐藏三列可按 `Ctrl+v`、`ll`、`x`。`:cut -3` 排除当前可见顺序的第三列，`_` 可恢复。按 `s` 或 `S` 升序或降序，再按一次相同的键取消排序。`:clean` 隐藏当前行中所有值都缺失的列，保留常量列。`u` 撤销，`Ctrl+r` 重做。
在某列按 `+`，可以清除只针对这一列的筛选。涉及其他列的复合条件继续生效。按 `_` 打开隐藏列列表，用空格选中要恢复的列，再按 Enter 恢复到隐藏前的位置。隐藏后如果重新排过列，恢复时会放到右侧。两种操作都可以按 `u` 撤销。

### 看频数，再打开对应的记录

重新打开工作簿，用 `gc` 跳到 `type`，按 `K`。频数表里有六种特征。输入 `/exon` 并按 Enter 定位到外显子项，再按一次 Enter，打开对应的 **2,811 条记录**。按 `q` 返回更新后的统计，原分组仍在时光标回到该组。用 `=` 或 `!` 直接筛选时，`q` 只撤去这层筛选。要一起打开几项，可先在频数表里用空格多选。

在数值列上按 `K` 可查看分布。频数和分箱都可用时，按 Tab 切换。运行 `:group seqid start:min,end:max`，可按参考序列查看行数和坐标范围。选中一组后按 Enter 打开该组的记录。支持 `mean`、`median`、`min`、`max`、`sum` 聚合。这里计数的是记录行。要数基因特征，先筛出 `type == "gene"` 的行。

### 计算字段与汇总分组

假设表中有 sample、batch、group、status 和 score 列。下列命令按当前可见记录及其显示顺序执行。

| 任务 | 命令 |
| --- | --- |
| 增加独立的评级列 | `:addcol grade = if($score >= 90, "A", "B")` |
| 预览已有列的修改 | `:mutate group = upper(trim(value()))` |
| 按精确键去重，每组保留第一条 | `:dedup sample,batch` |
| 按两列分组计数，求均值和中位数 | `:group group,status score:mean,score:median` |
| 按交叉组合计数或计算均值 | `:crosstab group status` 或 `:crosstab group status score:mean` |

`:addcol` 生成独立快照，遇到同名列会拒绝新增，隐藏列也参与检查。`:addcol` 和 `:dedup` 会固定之前的筛选和排序，按 `u` 可撤销。要修改选区或当前列，先选中区域或移到列标题，按 `m` 输入 `upper(trim(value()))` 等表达式。按 Enter 查看改动，再按 Enter 整批应用，按 Esc 取消。计算出错时整批停止。

在书签视图（`gm`）里新增的列也会出现在父表中。如果父表的筛选条件还隐藏了其他记录，ViTab 会提示需要多计算多少行。用 `:addcol! grade = $score * 2` 把这些行一起算入，或按 `q` 返回父表。任一行计算失败，整张表保持原样。如果父表的筛选依赖 `$NF`、`$0`、`$*` 或按末列排序，新增字段会改变这些条件的含义。ViTab 会阻止在 `gm` 中新增计算列或解包新属性。按 `q` 返回父表，改用固定字段或调整规则后再操作。只复用已解包的列仍然可行。

用 `$列名` 或 `$2` 引用源字段，`:mutate` 中可用 `value()` 引用当前格。表达式支持 `+`、`-`、`*`、`/`、`%`、括号、引号文本、`if(条件, 真值, 假值)`、`coalesce`、`concat`、`replace`、`trim`、`upper`、`lower`、`len`、`round`、`abs`、`floor`、`ceil`、`log10`、`basename`、`dirname`、`stem` 和 `extname`。算术运算遇到缺失值时结果留空。

用方向键在交叉表或多列分组结果中移动，按 Enter 查看当前格或分组对应的原始记录。按 `q` 返回并刷新汇总，再按一次关闭。交叉表会计入每项指标，超过 1,000,000 个结果格时停止计算。可先筛选或选择取值较少的分组列。

在命令行中每一步使用一个参数。用 `--group 'group,status score:mean'` 输出每组一行的结果，或按下面的例子生成交叉表。

```bash
vitab samples.tsv --dedup sample,batch --addcol 'grade = if($score >= 90, "A", "B")' \
  --crosstab 'group grade' --no-tui
```

### 读详情和并排对比

重新打开示例工作簿，输入下面的命令。以 `:` 开头的命令都在 ViTab 里输入，按 Enter 执行。

```text
:filter $type == "gene"
```

前两行是同一参考序列 `NC_000001.11` 上的 **DMAP1** 和 **NRAS**。

1. 在第一行按 Enter 打开详情，输入 `/DMAP1` 查找。用 `j`、`k` 在字段间移动，用 `J`、`K` 滚动长值。空格可切换是否显示缺失字段。
2. 按 `q` 回表格。在第一行按 `V`，按 `j` 把选区扩到第二行，再按 Enter 并排对比。
3. 按 `d` 只看差异，按 `e` 展开或收起键值字段。

对比不相邻的记录时，可以用空格给每行加书签，再对可见的 2–6 行运行 `:cmp`。超限时保留选择，缩小范围后再比较。`:mw` 只导出当前可见的书签记录。`gm` 还可查看被临时条件筛掉的书签，已移除的记录和已固定的筛选步骤仍限制范围。用 `]m`、`[m` 在书签之间跳转。下钻后按 `q` 返回，标记跟随原记录。只改标记不会改变父表的保存状态。撤销移除记录时，其标记也会恢复。核对 GFF 坐标时，把 `seqid` 和链方向一起看。

### 在可见单元格里查找替换

在 BED 表里选中 `chrom` 列，按 `v`，用 `j` 扩展到要处理的行，再输入 `:s/^chr\([0-9]\+\)$/\1/gc`。按下 `:` 时 ViTab 会自动插入 `'<,'>`。ViTab 在表格中标出当前匹配，在底部提示行显示替换前后的内容。每按一次 `y`，表格立即显示这次修改并跳到下一处。确认期间行序保持不变，结束后再应用筛选和排序。这个例子会把选区里的 `chr1` 改成 `1`，`chrX` 和未选中的列照原样保留。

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

替换在当前可见的可编辑字段中进行，源列与 `:unpack` 提取的快照独立匹配。表头和隐藏行列不参与。`:w cleaned.tsv` 导出当前视图，若遗漏了修改，退出保护仍然有效。用 `:clear` 恢复被筛掉的行，`_` 恢复隐藏列，完整导出 TSV 或 CSV。

### 编辑和粘贴单元格

单表和比较窗格中，`i` 从末尾编辑，`I` 从开头编辑，`a` 追加，`cw` 重写，`dw` 清空。**Esc 保留实际输入并退出编辑**，Enter 应用并下移，Shift+Enter 应用并移到上方同列。如果终端把 Shift+Enter 和 Enter 发成同一个按键，可用 `Ctrl+k` 上移。`u` 撤销，`Ctrl+r` 重做，`:w` 导出。

Tab 接受灰字，再按一次切换到右侧字段。Shift+Tab 返回。Esc 先收起候选，再按 Esc 结束编辑。Enter 只提交实际文本。`Ctrl+n/p` 浏览同列候选，`Ctrl+y/e` 从上方或下方逐字符取值，`Ctrl+x Ctrl+f` 补全文件路径。`Ctrl+v` 后按 Tab 或 Enter 可插入制表符或换行。

状态栏显示 `COL HEADER` 时，按 ↓ 回到第一行数据。状态栏显示 `FILE META` 时，可按 Esc 直接回到数据行。编辑和粘贴使用当前可见的数据格。

在 TSV、CSV 和 Excel 工作表中，`o` / `O` 立即在当前记录下方或上方显示一条带 `+` 的新行，原有记录向下让位。Tab 连填多个字段，`Ctrl+g` 或 F3 切换整行表单。整条记录一次提交和撤销，提交后才应用筛选与排序。空草稿按 Esc 放弃，Enter 插入空行。在行详情中用 `i`、`cw` 或 `o` 进入表单。矩形选区中按 `i` 可连续填写。

**从 VCF 开始新增行。** 运行 `:saveas view.tsv`，再按 `o` 或 `O`。ViTab 会核对并打开刚写出的副本，从对应位置起草新行。完成后用 `:w` 保存副本，`Ctrl+o` 返回原 VCF。若用 `:w view.tsv` 导出，同样可以接着按 `o`，打开副本后用 `:w!` 写回该副本。导出后若改了视图、数据或磁盘文件，请先重新导出当前视图。

重新打开副本时，ViTab 会沿用实际写出的分隔符，即使扩展名与之不符。若分隔符是制表符和逗号以外的字符，请先用 `:saveas -t fresh.tsv` 导出，再新增行。

`yw` 复制单元格，`yy` 复制行，`YY` 复制列，前缀数字指定数量。`4yw` 包含空字段。`p` 将格子或矩形覆盖到当前位置；整行用 `p` / `P` 插入下方或上方，`yyp` 直接复制当前行。先用 `V` 选行再按 `p` 可覆盖目标行。整行跨表优先匹配唯一同名列，无匹配时用可见顺序。

在正文粘贴 TSV 时从当前格覆盖，普通表格可扩展行列。在输入中粘贴可将多行保留在同一格。用 `:diffself` 审阅相对保存点的变化，`:diffself opened` 对照打开时的数据。`]c` / `[c` 前后定位，Enter 展开，`do` 恢复能定位的原值，`q` 返回。双表比较时 `do` 取对侧值，`dp` 发送当前值，在写入窗格撤销。

### 在 Vim 里编辑表格

完整、原顺序的表格上，`:vi --cell` 从当前字段进入 Vim 插入模式，普通 TSV、CSV 还可用 `:vi --insert` 新增多行。筛选、选列、排序或添加派生列后，这两个按位置回填的入口会提示改用 F2 或 `o`。

原生格式中，`:vi --cell` 可在可编辑字段启动 Vim。VCF 等格式的文件头只供查看。

要修改少数单元格，先试试[查找替换](#在可见单元格里查找替换)。需要直接改写多个值或调整一块区域的形状时，可以把选区交给 Vim。

按 F2、`:vi` 或 `:vim` 编辑当前数据。在筛选、排序或选列后，保留临时文件中的 `_vitab_row`、字段标识和行序，以便写回相应的可见字段并保留隐藏内容。`:vim --all` 按原顺序编辑完整表。**`:vim --view` 会用可见结果替换整张表。** `:vi +12` 定位到第 12 个物理行。

要局部编辑，在常规表格视图中选好单元格、行或列，再按 F2，或运行 `:'<,'>vim`。也可以用 `:2,5vim` 指定行。Vim 打开选区中的数据单元格，返回时按最初的选区位置写入。结果变大时，在选区下方、右方插入所需的整行或整列，周围数据随之平移。结果变小时，原选区内未覆盖的单元格清空。

在 Vim 中按 F2 或用 `:wq` 保存返回。保存前用 `:q!` 可放弃编辑。ViTab 把最后一次保存的结果记作一步历史，内容未变时不增加记录。按 `u` 恢复编辑前的表和视图，按 `Ctrl+r` 重做。导入失败时，ViTab 会显示临时文件的恢复路径。

F2 和 `:vi` 适用于采用标准双引号规则的普通 TSV 和 CSV，调用 PATH 里的 `vim`。Vim 保存后回到 ViTab，再用 `:w result.tsv` 写出文件。

ViTab 启动 Vim 时会跳过个人 vimrc 和插件，并禁用 modeline。选区含只读列时，请保留行标识、列布局和只读值。修改只读值会导致整次导入被拒，草稿会保留。选区全部只读时，ViTab 会直接提示。

## 写筛选条件

按 `F` 打开筛选编辑器。规则为空时可以直接输入。已有规则时，按 `i` 编辑选中的规则，或按 `o` 在下面新增一条。按 `Ctrl+s` 应用。也可以直接在命令栏输入一条表达式。

在筛选编辑器的普通模式下按空格可停用或启用一条规则。停用期间如果发生改名或调列，ViTab 会尽量让规则跟随原字段。出现 `[!]` 表示目前无法安全确定目标。可恢复原列或列序，也可以按 `S` 重写整条规则，按 Esc 回到普通模式后用空格启用。

```text
:filter $type == "gene" && $strand == "+"
```

Tab 补全当前输入，方向键挑选候选项。按 Enter 插入候选后，仍留在命令栏，命令填好后再按 Enter 执行。编辑文字时，可以用 `Ctrl+w` 删除前一个词或一段标点。终端支持时，`Alt+Backspace` 也能这样用。在 `:` 提示符按 `Ctrl+r` 可查找以前输入的命令。

在 `:w`、`:saveas`、`:diffsplit` 等命令后输入空格即可查看路径。相对路径从启动 ViTab 的工作目录开始。Tab 补全文件名或进入目录，Shift+Tab 反向选择。已有 `output.txt` 时，把光标放在 `:w ou.txt` 的 `ou` 后按 Tab，就会得到 `:w output.txt`。另存新文件时，输入 `:w new.tx` 再按 Tab 可补成 `:w new.txt`。灰字只作建议，按 → 接受。

比较时可输入 `:vertical diffsplit "other table.tsv" --key id`。在 `--key ` 后按 Tab 补全基表列，在 `--columns ` 后选择 `name` 或 `position`。编辑命令、使用搜索或查看差异详情时，按 F1 查看相关按键，再按 F1 或 Esc 返回。命令参数的候选来自当前输入，可用 `Ctrl+r` 单独找历史命令。

在筛选器的 `@文件:$列` 中，可以按 Tab 依次填写文件和列。引用工作簿时可用 `#` 选择工作表。搜索时可以补全表里的字面值，替换时可在模式、替换内容及标志的位置查看各自的候选。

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

输入 `:unpack +attributes:*` 提取当前可见记录的全部属性并保留原列，等价于指定来源的 `:unpack +attributes`。命令行用 `--unpack '+attributes:*'`。提取后各列独立，改源值不会刷新快照。按 `gd` 回看来源或定义。要只提取两列，可以用下面的命令。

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

如果 `:bed merge` 或 `:bed extend` 会漏掉已编辑的字段，请先保存这些修改。生成新表后，用 `:saveas new.tsv` 另选保存位置。按 `u` 可以回到原表。

### SAM 比对记录

打开 `vitab sample.sam`，或直接用 `samtools view` 管道传入 SAM。证据充分的无头 SAM 管道会自动识别；脚本或需要确定结果时请显式指定 `--filetype sam`（注意：`samtools view -h` 表示保留 SAM 头部，而 ViTab 的 `-H` 表示普通文本首行作为数据）。

```bash
samtools view sample.bam chr1:100000-110000 | vitab --tui
samtools view -h sample.bam chr1:100000-110000 | vitab --tui
samtools view sample.bam | vitab --filetype sam --cut QNAME,FLAG,MAPQ --no-tui
```

用 `:set ft?` 查看当前识别结果与来源；若需纠正，可直接用 `:set ft=sam` / `:set ft=tsv` / `:set ft=csv` / `:set ft=auto` 基于原文重建表格，并用 `u` / `Ctrl+r` 撤销或重做。

用 `:header` 查看 SAM 头部。光标停在 `FLAG` 单元格时，底栏会实时显示标志位摘要；按 `Enter` 在行详情中逐位展开全部 12 个标志位与推导状态（在详情内按 `[` / `]` 连续切换可见记录并保持焦点在 `FLAG`）。用 `:sam flag mapped primary !duplicate` 保留已比对、主比对且未标记为重复的记录。用 `:sam stats` 汇总当前记录，MAPQ 255 单独计为不可用。用 `:unpack +tags:NM,RG,AS` 展开可选标签。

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

`:vcf write subset.vcf` 写出选定的原生记录，包含已通过校验的原生字段修改、完整头和全部样本。独立提取列保存在 `:w review.tsv` 导出的可见视图中。

## 比较两个文件

在终端里用 `vitdiff` 比较两个文件。用[快速上手](#搜索编辑并另存一张小表)里生成的两份 CSV 试一下。按 `id` 配对后，可以看到订单 `A01` 的状态变化。

```bash
vitdiff --key id vitab-output/orders.csv vitab-output/orders-reviewed.csv
```

如果当前只装了 `vitab`，将命令中的 `vitdiff` 换成 `vitab --diff` 即可。通过 Cargo 安装到默认位置时，运行一次 `ln -s vitab ~/.cargo/bin/vitdiff` 就能使用短命令。已有的 `vitabdiff` 链接可以继续使用。

终端命令默认左右分屏，加 `-o` 切成上下分屏。用 `--key id` 按唯一列对齐，复合键可重复传入 `--key`。在 ViTab 里用 `:diffsplit other.tsv` 上下对照，用 `:vertical diffsplit other.tsv` 左右对照。

活动窗格中的当前行和当前列在普通区域显示为青色，在差异区域显示为紫色。交叉格的颜色更醒目。差异符号和变更字段的下划线仍可用于识别变化。单色主题用反显标出当前格。

| 任务 | 按键或命令 |
| --- | --- |
| 找到变化 | `]c` / `[c` 跳到下一处或上一处差异。`:diffonly` 在原来的双窗格中只看差异。用 ↑ / ↓ 选记录，← / → 或 `h` / `l` 选变化字段，Enter 回到完整对比并定位到该单元格。Esc 或再次输入 `:diffonly` 恢复完整对比。 |
| 查看一行的差异 | 在差异行按 Enter 打开 **Row differences**，直接定位到第一个变化字段。用 `Ctrl+f` / `Ctrl+b` 翻整页，`Ctrl+d` / `Ctrl+u` 翻半页，在字段上按 Enter 查看完整值。`:diffdetail` 也可查看当前配对记录。 |
| 核对列、表头或文件说明 | `:diffcolumns` 查看列对应关系和表头，`:diffmeta` 查看文件说明的差异。按 `g` 再按 Enter 可打开普通行详情，重新指定表头或文件说明。 |
| 切换窗格或排列方向 | 按 `Ctrl+w` 后按 `w` 切换窗格，按 `H` 改为左右，按 `K` 改为上下。 |

`:diffonly` 保留两侧原行号，隐去相同行和整列相同的字段。如果某列只在部分行有差异，其他行的相同值会留空，以便两边的列对齐。`""` 表示实际的空字符串，`∅` 表示缺少对应列。只在一侧存在的记录会在另一侧留出占位行。用 `Ctrl+f` / `Ctrl+b` 翻页。切换到只看差异不会改变原表的筛选、列顺序或导出范围。

有变化的单元格最醒目，差异行和列标题标出变化的位置，中间的分隔线标明文件边界。用 `-` 隐藏列、`dd` 移除记录、`u` 撤销，操作只应用于当前窗格。换列时，对侧也会显示对应列。顺序允许对齐时，缺少的行列用空白占位。长文本换行、固定列或转置可能限制对齐效果。

在路径字段上按 `gf` 打开文件，`Ctrl+o` 返回，`Ctrl+i` 前进。`gd` 定位字段定义或来源。通过 `gf` 打开多张表后，`:q` 先关闭当前文件并返回相邻表。`:wq` 保存后关闭当前文件，`:q!` 和 `ZQ` 放弃当前文件的修改。用 `Ctrl+w` 再按 `q` 或 `c` 关闭没有未保存修改的整个窗格。`:qa` 检查所有打开的表后退出，`:qa!` 放弃全部修改并退出。

从终端打开对比时，每个差异块前后保留 6 条记录，更远的相同行折成一条带计数的提示。在提示行按 `zo` 展开。要折回去，把光标移到展开区内任意一行，再按 `zc`。用 `za` 切换当前折叠，用 `zi` 暂停或恢复整个比较的折叠。按 `gg` 回到顶部时，折叠状态会保留。写出文件时仍使用当前表格的完整视图。

在对齐的窗格里，`j` 和 `k` 到可见区域边缘才开始滚动，一段折叠内容算一个屏幕行。每个窗格有独立的跳转历史。确认搜索、按行号定位或跳到差异后，按 Ctrl+o 返回，按 Ctrl+i 或在普通模式按 Tab 前进。

重定向输出或加 `--no-tui` 时，`vitdiff` 输出 JSON Lines。退出码 0 表示相同、1 表示有差异、2 表示出错。

TSV 和 CSV 按字段文本比较，`2026/12/16` 和 `2026-12-16` 算作不同。默认先对齐内容相同的行，再在变更区间内按原顺序匹配相似行。各字段权重相同，两边都为空的字段不计分。相似度只影响行的配对，按 Enter 仍能看到每个变化字段的原文。

缺少足够相似的记录或区间太大时，剩余记录按顺序逐行比较，多出的行标为新增或删除。用 `--columns name` 且没有可对应的列时，`?` 表示未配对。记录顺序发生变化时，建议用 `--key` 指定唯一标识列。

默认按实际记录内容对齐，行内字段按物理位置比较。表头也是参与匹配的一条记录，空列名或重名照常打开。列换了位置时，变化会反映在这些位置的值上。发现表头识别有误时，可选中正确的记录，按 `g` 再按 Enter，然后用 Tab 选择设为表头。需要优先按唯一列名对齐时，用 `--columns name`。用 `:diffmeta` 查看文件说明的差异。只有文件说明变化时，JSON Lines 仍会输出 `metadata` 记录并返回退出码 1。

### 练习只看差异

运行下面的命令生成两份示例订单。文件名已存在时会覆盖同名示例。

```bash
mkdir -p vitab-output
printf 'id\tdate\tstatus\titem\nA01\t2026/12/16\topen\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\topen\tBook\n' > vitab-output/before.tsv
printf 'id\tdate\tstatus\titem\nA01\t2026-12-16\tdone\tPen\nA02\t2026/12/17\tready\tBag\nA03\t2026/12/18\tready\tBook\n' > vitab-output/after.tsv
vitab --diff --key id vitab-output/before.tsv vitab-output/after.tsv
```

输入 `:diffonly`。两侧都应只剩第 1、3 条记录和 `date`、`status` 两列。第 1 行显示日期分隔符和状态的变化，第 3 行只显示状态。按 `j` 再按 Enter，回到完整对比的第 3 行状态格。用 `Ctrl+w` 再按 `K` 切换上下分屏。输入 `:qa` 退出。[观看录屏](examples/demos/README.md#简体中文)

## 移除行列并重复编辑

`dd` 移除当前行，`3dd` 移除三行。`V` 选行、`Ctrl+v` 选列、`v` 选矩形，再按 `d` 或 `x` 立即移除行、隐藏列或清空格子。矩形删除保留相邻格位置，可用 `p` 粘回。`u` 一步撤销。选区按 `c` 可统一赋值，`Ctrl+y/e` 从上方或下方填充。

`.` 重复最近一次支持的修改，如 `cwPASS` 后按 Esc，再按 `j.` 将下一格也改为 PASS。搜索、筛选和排序保留上次修改。开始新的编辑后，即使操作被拒绝或取消，`.` 也不会重新执行更早的删除。输入冒号命令后按 Esc 放弃草稿，仍可重复之前的操作。`:s/A/B/n` 这类只计数的查询成功时也保留上次操作。对可视选区执行替换命令时，即使带 `n`，也会清除上次操作。

比较窗格各自记录可重复的修改。用 `do` 或 `dp` 传值时，发起侧会清除上次操作。对侧只有在值被改写时才清除。隐藏列用 `-`，恢复用 `_`。

## 导出

普通文本表格在未转置时，用 `:w` 或 `:saveas` 保存完整视图，TSV、CSV 及其 gzip 文件会在表头和数据前保留文件说明行。可能被识别成表格内容的说明行会补上注释前缀。按行号范围或书签导出时不带文件说明。要包含说明，在可视模式向上选到说明栏，再导出为 TSV 或 CSV。目标格式省略已选说明时，写出提示会明确告知。只选表头运行 `:tomd`，会复制 Markdown 表头和分隔行。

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

按 `V` 选中行，或按 `Ctrl+v` 选中列，然后用 `:'<,'>w` 加文件名导出选区。在选区里按 `:` 时，会自动带上表示选区的范围标记。按 `y` 或 `Y` 复制选区，`Y` 会一并复制可用的列标题。剪贴板用不了时，可以导出到文件。`p` 和 `P` 使用最近复制的表格内容。在详情、对比、统计或分组中复制文本，或用 `:cli`、`:tomd` 复制后，两个窗格都会清除先前复制的表格内容。

普通 `:w` 会保护已有文件。用 `:saveas` 指定过的目标可以继续写入。确认要替换现有文件时用 `:w!`。Excel 导出只写一张纯数据工作表，公式、样式和其他工作表都不会随结果带出。ViTab 会保护当前工作簿原件，即使加 `!` 也需要指定另一个文件。原生生信输入文件同样受保护。表格视图可导出为 TSV。`:bed write` 和 `:sam write` 分别写出原生 BED 和 SAM。

普通表格中，按 `Ctrl+v` 再按 `ll` 选中三列，输入 `:saveas dates.tsv` 即可只保存这三列。选区覆盖全部可见行、所有修改和已有的文件说明时，保存后可直接用 `:q` 退出。若有文件说明，向上选到说明栏即可一并保存。后续不带范围的 `:w` 会写出整个可见视图。

按 `ZZ` 关闭当前表。

- 有待保存的变化时，`ZZ` 会先写入 `:saveas` 指定的默认文件。未指定默认文件时，ViTab 会保留修改并提示另存。
- 没有待保存的变化时，`ZZ` 直接关闭，不写文件。如果已指定默认文件，但文件已消失或无法确认最近一次保存到了该文件，ViTab 会停留在当前表。可用 `:q` 关闭或 `:saveas new.tsv` 另存。

筛选、隐藏列或指定行范围后，如果写入会把完整副本覆盖成子集，ViTab 会在写入前停下，`:wq!`、`:x` 和 `ZZ` 也一样。用 `:w subset.tsv` 另存子集。确实要覆盖可写的副本时，请单独执行 `:w! path.tsv`，检查结果再退出。仅排序、重排全部列或用 `dd` 明确删除记录后，仍可完整保存。

对比同一源文件的两个视图时，请另存到新路径。通过符号链接写入已打开或保存的文件时，链接名与原文件名的 gzip 后缀必须一致。

如果筛选或选列隐藏了修改，`:w new.tsv` 仍可导出当前结果，ViTab 会提示哪些改动尚未保存。`:wq` 会在写入前停下。可用 `:clear` 清除筛选，按 `_` 恢复列，再导出完整的 TSV 或 CSV。若只想保留已导出的部分，确认文件内容后可用 `:q!` 放弃其余修改。

改变行角色后，保存时应包含新表头的字段和转入正文的记录。要保留文件说明和无表头结构，请用普通 TSV、CSV 或对应的 gzip 文件。无表头文件重新打开时加 `-H`。如果 Excel、Markdown 或转置导出会遗漏修改，仍可用 `:w` 或 `:saveas` 按格式要求导出新副本，但 ViTab 会保留未保存提示。`:wq!` 也不能绕过这项检查。

批量导出用 `-o`，目标文件已存在时可能会被替换。输出路径以 `.md` 或 `.markdown` 结尾时会写成 Markdown，`.xlsx` 会写出纯数据工作簿。

```bash
mkdir -p vitab-output
vitab "$book" --head 5 -o vitab-output/preview.md
vitab "$book" --filter '$type == "gene"' --unpack attributes:gene,gene_biotype \
  --cut gene,seqid,start,end,strand,gene_biotype -o vitab-output/gene-features.xlsx
```

## 可重复的命令行流程

ViTab 按参数出现的顺序处理数据。筛选条件如果用 `$2` 这样的列号，可以先筛选，再用 `--cut` 调整列的位置。下面先从 `attributes` 提取基因名，再匹配[随附的基因名单](examples/genelist.txt)，最后输出 Markdown 表格。这个样例命中 **RET**。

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
| 输入和粘贴 | `cw` 改写，`i` 编辑，`o` 新增行，`p` 粘贴，F2 调用 Vim |
| 编辑和调整视图 | `dw` 清空，`dd` 移除行，`-` 隐藏列，`.` 重复，`u` / `Ctrl+r` 撤销或重做，`C` 选列，`s` / `S` 排序 |
| 查看和统计 | Enter 打开行详情，`K` 看列统计，用 `V` 选中 2–6 行后按 Enter 对比 |
| 选择和复制 | `v` / `V` / `Ctrl+v` 选矩形、行、列。`yw` / `yy` / `YY` 复制格、行、列。选区 `Y` 带表头 |
| 导航与审阅 | `gf` 打开来源表目录下的路径，`gd` 定位定义，`gm` 进入书签集合，`gr` / F5 刷新，`:diffself` 审阅修改 |
| 阅读宽表 | `Shift+空格` 或 `g` 再按空格切换固定列，`:pin [N]` 固定，`:unpin [N]` 解除固定，`:set wrap` 长文本换行，`:set colwidth=40` 调整列宽，`:transpose` 交换行列 |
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
| 编译后功能看起来没变化 | 用 `command -v vitab` 确认路径。比较 `vitab --version` 和 `./target/release/vitab --version` 输出的构建时间和 Git 标识 |
| 所有内容挤在一列 | 试试 `-d comma`、`-d tab` 或文件实际使用的分隔符 |
| 第一条数据被当成了表头 | 普通文本用 `-H` 重新打开，再用 `$1`、`$2` 等引用列 |
| ViTab 提示列名找不到 | 用 `gc` 或 Tab 核对名称。带空格或标点的列名可以写成 `${Column Name}` |
| 搜索到内容，行数却没变 | 搜索只定位匹配结果。按 `g=` 把最近的搜索变成筛选 |
| 按 `q` 还在 ViTab 里 | `q` 关闭面板、退回一层筛选或下钻。要退出应用，输入 `:q` |
| 用了 `:clear`，较早的筛选还在 | 用 `u` 回到较早的视图，或重新打开原文件再应用所需步骤 |
| 导出时提示文件已存在 | 换个文件名。确认要覆盖时可用 `:w!` 或 `:tomd!` |
| 复制后粘贴不出来 | 先看状态栏反馈。远程终端可能要启用终端剪贴板功能。也可以直接导出到文件 |

ViTab 使用 [MIT 许可证](LICENSE)发布。

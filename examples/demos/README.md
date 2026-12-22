# ViTab terminal demos

[简体中文](#简体中文)

Four recordings use the [GRCh38.p14 example workbook](../GRCh38.p14_genomic.gff.example.xlsx). The split-pane demo uses two small order tables from the guide. Follow the key and command captions above the terminal as you watch. You can pause, jump to a step, or view the terminal full screen.

Download [ViTab-demos.html](ViTab-demos.html) and double-click it to open the demos. Use **English** or **简体中文** in the top-right corner to switch languages. The file includes the player and all five recordings for offline use. On GitHub, use the download button on the file page.

For command-line playback at the same pace, download a recording and run `asciinema play --speed 0.6 detail-compare.cast` with asciinema 3 or later.

| Recording | Follow along in the guide |
| --- | --- |
| [Choose columns and filter to gene rows](select-filter.cast) | [Choose and reorder columns](../../README.md#choose-the-columns-you-need) |
| [Read attributes and compare DMAP1 with NRAS](detail-compare.cast) | [Compare rows in one table](../../README.md#read-and-compare-records) |
| [Count feature types and drill into exons](summary-drill.cast) | [Open the rows behind a count](../../README.md#count-values-and-open-the-rows-behind-a-count) |
| [Extract attributes and match a gene list](unpack-match.cast) | [Extract columns](../../README.md#extract-columns) and [match a list](../../README.md#match-a-list-from-another-file) |
| [Show only changed cells in split panes](diffonly.cast) | [Create the sample orders and try `:diffonly`](../../README.md#try-the-changes-only-view) |

In the picker, search for `st`, press Tab twice to add `start` and `strand`, then press ← and type `end` followed by Tab to insert it between them. Enter applies the five checked columns.

For a plain CSV exercise or to compare separate files, see [Search, edit, and save](../../README.md#search-edit-and-save-a-small-table) and [Compare two files](../../README.md#compare-two-files). The offline page uses [asciinema Player v3.19.0](https://github.com/asciinema/asciinema-player/releases/tag/v3.19.0) under the [Apache 2.0 license](vendor/asciinema-player.LICENSE.txt).

## 简体中文

前四段演示使用 [GRCh38.p14 示例工作簿](../GRCh38.p14_genomic.gff.example.xlsx)。第五段用手册中的两份示例订单演示文件对比。播放时，终端上方会显示当前按键和输入命令。可以暂停、跳到指定步骤或全屏查看。

下载 [ViTab-demos.html](ViTab-demos.html) 后，双击即可打开演示。用右上角的 **English** 或 **简体中文** 切换语言。播放器和五段录制已打包在文件中，断网也能看。在 GitHub 上可使用文件页面的下载按钮。

如需在终端里以同样的速度播放，可下载录制文件，用 asciinema 3 或更新版本运行 `asciinema play --speed 0.6 detail-compare.cast`。

| 录屏 | 手册中的操作步骤 |
| --- | --- |
| [选列并筛出基因记录](select-filter.cast) | [选择并调整列顺序](../../README.zh-CN.md#只留下要看的列) |
| [读取属性并对比 DMAP1 和 NRAS](detail-compare.cast) | [在同一张表里并排对比记录](../../README.zh-CN.md#读详情和并排对比) |
| [统计特征类型并下钻到外显子](summary-drill.cast) | [从频数打开对应记录](../../README.zh-CN.md#看频数再打开对应的记录) |
| [提取属性并匹配基因名单](unpack-match.cast) | [提取字段](../../README.zh-CN.md#把字段提取成列)，再[用另一份名单筛选](../../README.zh-CN.md#用另一个文件里的名单筛选) |
| [双窗格中只看变化的单元格](diffonly.cast) | [创建示例订单并试用 `:diffonly`](../../README.zh-CN.md#练习只看差异) |

选列演示中，搜索 `st` 后连按两次 Tab，加入 `start` 和 `strand`。按 ←，输入 `end` 再按 Tab，就能把它插到两列之间。最后按 Enter 应用已勾选的五列。

普通表格的入门练习见[搜索、编辑并另存一张小表](../../README.zh-CN.md#搜索编辑并另存一张小表)。需要比较两个文件时，见 [vitdiff 的用法](../../README.zh-CN.md#比较两个文件)。

播放器使用 [asciinema Player v3.19.0](https://github.com/asciinema/asciinema-player/releases/tag/v3.19.0)，遵循 [Apache 2.0 许可](vendor/asciinema-player.LICENSE.txt)。

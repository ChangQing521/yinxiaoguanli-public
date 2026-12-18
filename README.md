<div align="center">

  <img src="app/assets/sound-library-logo.svg" alt="声库应用图标" width="104" />

  <h1>声库 · Windows 本地音效素材库</h1>

  <p>用关键词找到音效，点一下波形试听，再把原文件拖入剪辑软件。</p>

  <p>
    <img src="https://img.shields.io/badge/Windows-x64-0078d4?style=flat-square" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Rust-2024-292929?style=flat-square&logo=rust&logoColor=white" alt="Rust 2024" />
    <img src="https://img.shields.io/badge/GPUI_Kit-0.7.0-456751?style=flat-square" alt="GPUI Kit 0.7.0" />
    <img src="https://img.shields.io/badge/SQLite-FTS5-003b57?style=flat-square&logo=sqlite&logoColor=white" alt="SQLite FTS5" />
    <img src="https://img.shields.io/badge/Audio-Symphonia-456751?style=flat-square" alt="Symphonia 音频解码" />
  </p>

</div>

<p align="center">
  <a href="docs/screenshots/browse.png"><img src="docs/screenshots/browse.png" alt="浅色界面按关键词检索环境音，对比波形、时长和标签" width="100%"></a>
</p>

<p align="center">
  <a href="docs/screenshots/library.png"><img src="docs/screenshots/library.png" alt="深色紧凑视图中的素材目录与搜索结果" width="49%"></a>
  <a href="docs/screenshots/playback-tags.png"><img src="docs/screenshots/playback-tags.png" alt="试听时编辑素材标签" width="49%"></a>
</p>

<p align="center"><em>使用示例素材库演示关键词检索、波形浏览和标签编辑。点击图片可查看原图。</em></p>

## 项目简介

剪一段雨夜追逐戏时，你可能要在几个素材盘里找雨声、脚步声和关门声。声库把这些目录放进同一个本地索引。你可以按文件名、标签或所在目录查找，在结果列表里直接试听，保留原来的文件夹结构。

## 从搜索到剪辑

1. **添加目录**　用左侧的添加按钮选择音效文件夹。导入时可在设置中开启自动生成波形，调整并发数。
2. **缩小范围**　输入 `脚步 石板`，按 `Enter` 搜索。多个关键词用空格分隔，还可以按格式、时长或标签筛选。
3. **对比声音**　点击波形跳到想听的位置，用 `↑` 和 `↓` 切换素材。遇到合适的声音，先收藏或加上场景标签。
4. **拖入剪辑软件**　按住“拖出原始文件”按钮，拖到 DaVinci Resolve 或 Premiere Pro。拖出的是完整原文件，波形上的试听位置不会裁切音频。

## 核心能力

| 模块 | 能做什么 |
| --- | --- |
| 素材检索 | 中文和多关键词搜索，按目录浏览，按文件类型、时长和读取状态筛选 |
| 波形试听 | 列表与网格预览，手动或悬停试听，单条循环和连播，切换目录时保留播放队列 |
| 素材整理 | 保存收藏、标签和备注，重命名或删除标签，在资源管理器中定位原文件 |
| 数据管理 | 分开保存素材索引与波形缓存，在设置中迁移数据目录，重启后生效 |

## 搜索性能

首批查询先在一小段文件 ID 范围内查找，结果不够一页时再执行完整查询。新建素材库时，SQLite FTS5 会为长度为 2 和 3 的词首片段建立前缀索引。界面先显示首批结果，再统计精确总数和匹配的目录。

下表摘录了项目在同一份 **232,954 条素材**索引上的历史基准。时间为核心查询返回首批结果的中位数，不包含界面渲染和音频加载。

| 关键词 | 优化前 | 优化后 |
| --- | ---: | ---: |
| `音` | 52.8 ms | 2.8 ms |
| `wav` | 37.4 ms | 2.7 ms |
| `水` | 3.8 ms | 5.9 ms |

七组查询的命中总数和前两页顺序均与优化前一致。命中较少时，首次探测会增加开销。表中“水”的查询慢了 2.1 ms。

## 构建与启动

在 Windows x64 上安装 Rust MSVC 工具链和 Visual Studio C++ Build Tools，并勾选 Windows SDK。项目曾用 Rust 1.97.1 验证构建。

在 PowerShell 中克隆项目并构建。首次使用可将仓库根目录设为工作目录，已有素材库时请改用保存原配置的目录。

~~~powershell
git clone https://github.com/ChangQing521/yinxiaoguanli.git
Set-Location yinxiaoguanli
$env:SOUND_LIBRARY_WORKSPACE_DIR = (Get-Location).Path
New-Item -ItemType Directory -Force .sound-library-data | Out-Null
cargo build --locked -p sound-library-native --release
.\启动原生版.ps1
~~~

启动脚本会打开已构建的程序。常规发布版位于 `target/release/sound-library-native.exe`。未设置工作目录时，程序使用启动时的当前目录。启动脚本会把当前目录设为仓库根目录。已有素材库请继续使用原来的工作目录。

**可选解码工具**　部分格式需要 FFmpeg。将 `ffmpeg.exe` 和 `ffprobe.exe` 一起放在应用程序所在目录，或将同时包含两者的目录加入 `PATH`，再启动声库。

## 本地数据与备份

工作目录下的 `.sound-library-settings.json` 保存数据目录和波形缓存设置。未自定义路径时，以下文件位于工作目录中的 `.sound-library-data`。

| 文件 | 内容 |
| --- | --- |
| `sound-library.sqlite3` | 素材索引、收藏、标签和备注 |
| `sound-library-waveforms.sqlite3` | 可重新生成的波形缓存 |
| `native-ui-preferences.json` | 界面布局、试听偏好和搜索历史 |

备份前先退出声库。要保留收藏、标签和备注，请备份主数据库 `sound-library.sqlite3`。音频原件仍在原目录中，需要单独备份。

**移除目录会清除该目录及子目录的索引、收藏和标注。** 原始音频文件会保留，重新添加目录只能重建索引。

## 开发与验证

- [桌面应用](app/src/) 包含 GPUI 界面、波形绘制、播放队列和 Windows 原生文件拖放。
- [素材库核心](crates/library-core/src/) 负责目录扫描、检索与分页、音频解析和波形缓存。
- [核心集成测试](crates/library-core/tests/) 覆盖目录操作、素材检索与标签匹配。

在仓库根目录运行核心测试。

~~~powershell
cargo test --locked -p sound-library-core --release
~~~

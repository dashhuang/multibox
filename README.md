# Multibox

简体中文 | [English](README.en.md)

**给游戏开发用的 `git worktree`：新工作区一建好就能干活，不用等重新导入、重新编译。**

`git multibox add` 接受与 `git worktree add` 完全相同的参数，建出来的也是标准的 Git 工作区，但会自动把当前工作区中可安全复用的缓存（如 Unity `Library/`、Rust 已编译依赖、TypeScript `.tsbuildinfo`）一起带过去。适合一台机器上多个 AI Agent 或开发者并行干活，也适合在旁边试一个分支，主工作区和开着的编辑器全程不受影响。

---

## 实测表现

Windows 和 macOS 上各测了 Unity 6、Rust、pnpm 三类真实工程，零配置同盘公平对比原生 `git worktree`：

![Multibox 实测对比：Unity 6 NTFS 从 1,165 秒降至 91 秒（快 12.8 倍），Dev Drive 仅 80 秒且省 94% 空间](docs/images/benchmark-zh.png)

<details>
<summary>展开查看完整实测数据表（Windows NTFS / Dev Drive 与 macOS APFS）</summary>

### Windows

测试机：32 线程、61 GiB 内存、Gen4 NVMe，普通 NTFS 盘和 Dev Drive 各测一遍。时间从创建工作区算起，到跑完所列步骤为止。

| 工程与步骤 | NTFS 原生 | NTFS Multibox | Dev Drive 原生 | Dev Drive Multibox |
| --- | --- | --- | --- | --- |
| Unity 6 游戏，104,330 个文件：创建并首次打开 | 1,165 秒 | **91 秒** | 873 秒 | **80 秒** |
| 之后占用的磁盘 | 49.5 GiB | **15.3 GiB** | 47.8 GiB | **2.9 GiB** |
| Rust 工作区，970 个包：创建并编译测试 | 238 秒 | **156 秒** | 233 秒 | **148 秒** |
| 之后占用的磁盘 | 30.2 GiB | **27.5 GiB** | 30.3 GiB | **24.5 GiB** |
| 带 Rust 组件的 pnpm monorepo：创建、装依赖、类型检查、开发构建、打安装包 | 497 秒 | **361 秒** | 498 秒 | **326 秒** |
| 之后占用的磁盘 | 5.2 GiB | **3.0 GiB** | 4.7 GiB | **1.9 GiB** |

### macOS

APFS 上文件在被修改之前默认共享，效果与 Windows Dev Drive 相同，无需额外设置。

| 工程与步骤 | 原生 | Multibox |
| --- | --- | --- |
| Unity 6 工程，202,929 个文件、47 GiB（M4 Mac mini）：创建 | 49 秒 | **15 秒** |
| 之后占用的磁盘 | 8.4 GiB，不含 `Library/` | **110 MiB，含 `Library/`** |
| 首次打开 | 未测 | 82 秒，只导入 1 个资源 |
| Rust 工作区，Multibox 自己的 38 个包（Mac Studio）：创建并编译测试 | 2.2 秒，编译 38 个包 | **1.4～1.7 秒，编译 3 个包** |
| 同一个 pnpm monorepo，2,328 个包（Mac Studio）：创建并装依赖 | 12 秒 | 12 秒 |
| 装完依赖后占用的磁盘 | 1.5 GiB | **1.1 GiB** |

> 说明：macOS 上的工程和步骤与 Windows 不完全相同（Rust 为 Multibox 自身小工作区，pnpm 只测到装完依赖，Unity 原生首次打开未测）。两套系统上 pnpm 纯装依赖的耗时都与原生相同，因为 `node_modules/` 刻意不带过去（pnpm 已走全局共享 store）。合并结果与原生工作区完全一致，连提交 ID 都相同。

</details>

完整测试方法、单步耗时（如删 10 万文件 `18.3s → 0.30s`、首次 `git status` `0.43s → 0.10s`）与硬链接安全验证见 [docs/benchmarks.md](docs/benchmarks.md)（英文）。

---

## 工作原理

![Multibox 核心原理：注册 Worktree、克隆文件与缓存、复用 Git Index、精准对齐目标提交](docs/images/architecture-zh.png)

Multibox 只在确实划算且不污染源工作区的地方携带缓存；对于无内置适配器的仓库，行为与原生 `git worktree add` 完全一致。

---

## 工作区管理器

`git multibox ui` 打开原生桌面窗口（基于 GPUI）：一眼看清每个工作区的真实磁盘占用、Multibox 省下的空间与导入/编译次数、未提交改动和合并状态；支持新建、合并、删除、锁定，以及已合并工作区与中断残留目录的一键安全清理（删前都会先列出清单并确认）。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/ui-dark.png">
  <img alt="Multibox 工作区管理器：顶部是总占用、磁盘剩余和可清理的空间，中间是工作区列表和各自的状态，右侧是选中工作区的占用明细和 Git 信息" src="docs/images/ui-light.png">
</picture>

界面各项指标与操作详见 [crates/multibox-ui/README.md](crates/multibox-ui/README.md)。

---

## 快速上手

![Multibox 3 步上手与平台支持状态](docs/images/quickstart-zh.png)

---

## 安装

Windows（PowerShell）：

```powershell
irm https://raw.githubusercontent.com/fpgames/multibox/main/install.ps1 | iex
```

macOS：

```bash
curl -fsSL https://raw.githubusercontent.com/fpgames/multibox/main/install.sh | sh
```

安装脚本会下载最新的[发布版本](https://github.com/fpgames/multibox/releases)，核对 `SHA256SUMS` 后同时装好命令行工具（`git-multibox`）和桌面管理器（`multibox-ui`）。macOS 默认装在 `~/.local/bin`，不在 `PATH` 中时会给出提示。也可以用 Rust 从源码编译：

```bash
cargo install --locked --git https://github.com/fpgames/multibox git-multibox multibox-ui
```

后续在任意目录运行 `git multibox update` 即可自更新（`--check` 仅检查版本，`--force` 强制重装）。更新走系统自带 `curl` / `tar` 并校验 `SHA256SUMS`，不需要安装 Rust；Windows 上更新前请先关闭管理器窗口。

---

## CLI 与 AI Agent 操作手册

> 以下为面向开发者与自动化 / AI Agent 的纯文本参考。注意查看帮助请用 `git multibox -h`（不要用 `--help`，Git 会将其拦截为查询 man 手册）。

### 常用命令

```bash
git multibox add ../feature -b feature      # 代替 git worktree add，自动携带安全缓存
git multibox finish ../feature              # 合并回当前分支，成功后自动删工作区与分支
git multibox remove ../feature              # 丢弃工作区（瞬时返回，后台清理；加 --wait 前台等待）
git multibox init                           # Windows 推荐跑一次：创建 Dev Drive 并迁移工程，不耽误干活
git multibox ui                             # 打开桌面工作区管理器
git multibox doctor                         # 检查当前机器与仓库支持的加速能力及配置状态
git multibox disk                           # 查看卷剩余空间、Dev Drive 虚拟盘与迁移留下的原工程
```

其他标准子命令 `list`、`lock`、`unlock`、`move`、`prune`、`repair` 直接透传给 `git worktree`。

### AI Agent / 脚本集成要点

- **结构化输出与预检**：
  - `git multibox add --json ../feat -b feat`：在 stdout 输出 JSON 结果（包含路径、模式与环境变量提示）。
  - `git multibox add --dry-run ../feat -b feat`：只预览会克隆哪些文件/缓存，不落地修改。
  - `git multibox disk --json`：以 JSON 返回磁盘与 Dev Drive 空间信息。
- **隔离打开中的主编辑器**：
  - 在没有单独开编辑器的 Unity 工作区里，直接执行工具命令可能会回落到开着的主编辑器。执行 `eval "$(git multibox env)"` 设置隔离环境变量，或显式传 `--project-path`。
  - `remove` 和 `finish` 在目标工作区正被编辑器打开时会自动拒绝（`remove -f` 可强制移除）。
  - Cindy 会话正在用的工作区不能删除或合并，`-f` 也不行；但会话做完后可以在自己的工作区里直接 `git multibox remove .` 删掉它（Windows 上在命令结束后立即由后台完成）。Cindy 已退出、超过两次心跳没刷新的占用记录不再拦截。
- **`add` 扩展选项**（同时兼容全部 `git worktree add` 参数）：
  - `--from <worktree>`：指定从某个已有工作区克隆，而非当前工作区。
  - `--no-cache`：不携带忽略的缓存目录。
  - `--copy` / `--reflink`：强制指定克隆模式（`--reflink` 在不支持的卷上直接报错退出）。
- **合并与清理安全规则**：
  - `git multibox finish [--keep-branch] <worktree> [-- <merge options>]` 需在接收合并的工作区运行；合并前检查提交与工作区干净状态，遇冲突自动停下且不删除任何目录。Unity 仓库会自动追加 `-X find-renames=90%` 避免 `.meta` 误配对。
  - `git multibox disk --delete-original`：清理 `init` 迁移后保留的 `<name>.multibox-original` 备份目录（删前会比对提交与改动，避免误删未同步内容）。

### Windows Dev Drive 与仓库配置

- **Windows 强烈建议跑一次 `git multibox init`**：NTFS 上大部分文件需要复制（仅只写一次缓存走硬链接）；Dev Drive（ReFS）与 macOS APFS 一样走写时复制 Reflink，新建工作区几乎不占额外空间。`init` 会在新建的 VHDX 虚拟盘上搭建 Dev Drive 并迁移工程，迁移期间主工程可继续使用。
- **自定义携带规则**：默认零配置；如需增减携带路径、关闭某个引擎适配器或调整合并参数，可在仓库根目录放置 `.multibox.toml` 或 `.worktreeinclude`。完整语法、原理与全部参数见 [docs/guide.md](docs/guide.md)（英文）。

---

## 状态

早期版本。已在 Windows 和 macOS 上用于真实的 Unity 6、Rust 和 pnpm 工程，每次改动都在 Windows（NTFS 和 Dev Drive）与 Apple Silicon Mac 上运行测试。Linux 可编译但尚未测试；Unreal Engine 适配在计划中。

## 致谢

工作区管理器使用 [GPUI](https://www.gpui.rs)（Zed 编辑器的 GPU 加速 UI 框架）与 [GPUI Kit](https://github.com/longbridge/gpui-kit) 构建，图标来自 [Lucide](https://lucide.dev)。所有第三方依赖许可证均附于每个发布包的 `THIRD-PARTY-LICENSES.md` 中。

## 许可证

MIT 或 Apache-2.0，任选其一。

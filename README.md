# LLC BABEL Rust

LLC BABEL Rust 是 [LLC_BABEL](https://github.com/LocalizeLimbusCompany/LLC_BABEL) 的 Rust 实现，面向 Windows 10 及以上版本的 x64 系统，用于为《边狱公司》（Limbus Company）的下载 CDN、公告和 API 连接选择当前网络环境下表现较好的 IPv4 地址。

本仓库保留原项目的核心用途与安全边界，同时以 Rust 重新实现桌面界面、DNS/DoH 查询、HTTPS 探测、地址选择和 hosts 管理，不依赖 .NET 运行时。

## 与原项目的关系

- 原项目：[LocalizeLimbusCompany/LLC_BABEL](https://github.com/LocalizeLimbusCompany/LLC_BABEL)
- 原作者与维护组织：ZengXiaoPi、都市零协会汉化组（LocalizeLimbusCompany）及原项目贡献者
- Rust 实现维护者：[ophielel](https://github.com/ophielel)
- 本实现参考并延续原项目的业务域名、测速流程、hosts 标记和安全约束
- 本仓库是独立维护的 Rust 实现，不代表原项目维护者发布的官方版本；本仓库的问题请勿直接提交到原项目

感谢原项目作者及所有贡献者完成 LLC BABEL 的设计与实现。原项目版权声明继续保留，本 Rust 实现维护者的版权声明也已加入本仓库的 [`LICENSE`](LICENSE)。

## 功能

- 调用随程序提供的 CloudflareSpeedTest，为三个游戏下载域名选择同一个 Cloudflare IPv4 地址
- 通过系统 DNS、阿里公共 DNS（DoH）和 DNSPod（DoH）收集 CloudFront 候选地址
- 保留真实域名的 TLS SNI、证书校验和 HTTP Host，分别验证 API 与公告域名
- 仅在用户确认并通过 Windows UAC 授权后写入系统 hosts
- 写入前保留最近一次 hosts 备份，并支持从界面还原
- 对 CFST 可执行文件进行固定 SHA-256 校验
- 提供不访问公网、不修改真实 hosts、不会弹出 UAC 的自动测试

优选结果受运营商、地区、网络负载和上游服务状态影响，不能保证在所有网络环境下都能提升连接质量。

## 使用要求

- Windows 10 或更高版本（x64）
- 能访问公共 DNS/DoH、测速地址及游戏相关域名的网络
- 运行预编译版本不需要安装 .NET 或 Rust
- 从源码构建需要 Rust 1.93 或更高版本
- 写入或还原系统 hosts 时需要同意 Windows UAC 管理员授权

## 运行

打包后的程序位于：

```text
dist/LLC_BABEL/llc-babel.exe
```

启动程序后点击“开始优选”。测速本身不会修改系统设置；只有点击“写入 hosts”、确认操作并通过 UAC 后，结果才会应用到系统 hosts。

系统 hosts 默认位于：

```text
C:\Windows\System32\drivers\etc\hosts
```

最近一次写入前的备份位于同目录的 `hosts.llcbabel.bak`。程序只管理 LLC BABEL 的标记块，块外内容会被保留。

## 从源码构建

在仓库根目录执行：

```powershell
cargo build --workspace --release --locked
```

生成可直接运行的本地目录：

```powershell
powershell -ExecutionPolicy Bypass -File scripts/package.ps1
```

打包脚本会在复制 `cfst.exe` 前校验其 SHA-256；应用运行时也会再次校验。

## 测试与检查

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

真实网络 CloudFront 冒烟测试默认不会运行。如需显式执行：

```powershell
cargo test -p llc-babel-core --test live_cloudfront -- --ignored --nocapture
```

该测试只访问 DNS、DoH 和业务 HTTPS 端点，不会修改 hosts。

## 项目结构

```text
crates/llc-babel-app/       egui 桌面界面与任务编排
crates/llc-babel-core/      DNS、DoH、HTTPS 探测、地址选择和 hosts 文本处理
crates/llc-babel-windows/   CFST 进程管理、原子 hosts 操作和 UAC helper
CFST/                       CloudflareSpeedTest 可执行文件与候选地址
scripts/package.ps1         Release 构建与本地打包脚本
```

## 许可证与第三方组件

本仓库中源自原项目或依据原项目改写的部分继续保留原项目版权声明；Rust 实现的新增修改由 ophielel 维护。两部分自有源码均采用 [MIT License](LICENSE)。使用、修改或再分发时必须保留相应版权声明和 MIT 许可证文本。本仓库不会改变原项目或任何第三方组件的许可条件。

`CFST/cfst.exe` 来自 [XIU2/CloudflareSpeedTest](https://github.com/XIU2/CloudflareSpeedTest)，以独立进程方式调用，仍遵循 [GNU GPL v3.0](https://github.com/XIU2/CloudflareSpeedTest/blob/master/LICENSE)。本仓库的 MIT License 不适用于该可执行文件；再分发包含它的软件包时，分发者必须自行满足 GPLv3 的许可证文本、对应源码及其他传递要求。

Rust 依赖的版本固定在 `Cargo.lock` 中，各依赖继续遵循其作者声明的许可证。更多说明参见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)。

《边狱公司》（Limbus Company）的名称、素材及商标归 Project Moon 或相应权利人所有。Cloudflare、Amazon Web Services 及其他第三方名称和商标归各自权利人所有。本项目是社区工具，与上述权利人不存在官方隶属或背书关系。

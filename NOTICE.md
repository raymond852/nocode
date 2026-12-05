# NOTICE

NoCode 是 ZCode 的 Rust 桌面重写版，只保留桌面应用。原项目 ZCode（v3.17.1）以
Apache License 2.0 发布；本项目沿用同一许可，并保留了原项目的部分提示词、错误文案和
行为语义。原项目声明见其仓库根目录的 `LICENSE` 与 `NOTICE.md`。

本项目的第三方依赖（crates.io 包、字体、图标等）各自遵循其自身许可，Apache-2.0
不替代、也不扩展这些第三方条款。

与 AI 输出和执行权限相关的提醒同样适用：模型生成的代码、命令和文件可能出错；文件、
终端、Git 与外部进程均在当前操作系统账号的权限范围内运行，请自行审查并在重要操作前
保留可恢复的备份。

## 第三方数据

`crates/nocode-core/src/permission/bash_command_registry.json`（Bash 规则建议用的命令表）裁剪自原项目的
`apps/zcode-cli/packages/core/src/tool/handlers/generated/bash-command-registry.ts`，后者由
`@withfig/autocomplete` 2.692.3 生成：npm 包的元数据记为 ISC，源码仓库带 MIT 许可，原项目保留了 MIT 声明，
这里照样保留。转换脚本见 `scripts/convert-bash-command-registry.py`。

```text
MIT License

Copyright (c) 2021 Hercules Labs Inc. (Fig)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

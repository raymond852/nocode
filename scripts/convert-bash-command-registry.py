#!/usr/bin/env python3
"""把原版生成的 Bash 命令表转成 NoCode 用的裁剪版 JSON。

输入是原版仓库里由 @withfig/autocomplete 生成的
`apps/zcode-cli/packages/core/src/tool/handlers/generated/bash-command-registry.ts`，
输出 `crates/nocode-core/src/permission/bash_command_registry.json`。

只留规则建议用得到的部分：子命令名、选项名（分成不带参数和带参数两组）、
「参数是命令 / 模块」两个标志位。每个节点写成
`[名字, 不带参数的选项, 带参数的选项, 标志位, 子命令]`，末尾的空项省掉；
顶层按命令名索引，顶层节点自己的名字用不到，也省掉；子节点没有子命令、
参数也不是命令时，它的选项不影响结果，同样省掉。

用法：python3 scripts/convert-bash-command-registry.py <bash-command-registry.ts> [输出路径]
"""

import json
import re
import sys
from pathlib import Path

ARG_IS_COMMAND = 1
ARG_IS_MODULE = 2
DEFAULT_OUTPUT = (
    Path(__file__).resolve().parent.parent
    / "crates/nocode-core/src/permission/bash_command_registry.json"
)


def read_constant(source: str, name: str) -> str:
    match = re.search(rf'export const {name} = "([^"]*)";', source)
    if not match:
        sys.exit(f"missing {name}")
    return match.group(1)


def read_registry(source: str) -> dict:
    marker = "export const BASH_COMMAND_REGISTRY: Readonly<Record<string, BashCommandRegistryNode>> = "
    start = source.index(marker) + len(marker)
    end = source.rindex(";")
    return json.loads(source[start:end])


def option_table(options: list) -> tuple[list, list]:
    """选项名分成不带参数和带参数两组。同一个名字以第一次出现的写法为准（原版按顺序找第一个）。"""
    takes_value: dict[str, int] = {}
    for names, value in options:
        for name in names:
            takes_value.setdefault(name, value)
    plain = sorted(name for name, value in takes_value.items() if value == 0)
    with_value = sorted(name for name, value in takes_value.items() if value == 1)
    return plain, with_value


def prune(node: list, root: bool = False) -> list:
    names, options, flags, children = node
    flags &= ARG_IS_COMMAND | ARG_IS_MODULE
    if not root and not children and not flags:
        # 走到没有子命令、参数也不是命令的子节点后不会再往前缀里加词，它的选项用不到。
        # 顶层的选项还要用来跳过 `make -C dir test` 这类前导选项，不能省
        options = []
    plain, with_value = option_table(options)
    out = [
        [] if root else names,
        plain,
        with_value,
        flags,
        [prune(child) for child in children],
    ]
    while out and out[-1] in ([], 0):
        out.pop()
    return out


def main() -> None:
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    source = Path(sys.argv[1]).read_text(encoding="utf-8")
    output = Path(sys.argv[2]) if len(sys.argv) == 3 else DEFAULT_OUTPUT
    registry = read_registry(source)
    pruned = {
        "version": read_constant(source, "BASH_COMMAND_REGISTRY_VERSION"),
        "hash": read_constant(source, "BASH_COMMAND_REGISTRY_HASH"),
        "commands": {name: prune(node, root=True) for name, node in sorted(registry.items())},
    }
    text = json.dumps(pruned, ensure_ascii=False, separators=(",", ":"))
    output.write_text(text + "\n", encoding="utf-8")
    print(f"{len(registry)} commands, {len(text.encode('utf-8'))} bytes -> {output}")


if __name__ == "__main__":
    main()

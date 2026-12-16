"""可复用库（findx2-pinyin → xdoc-model → xdoc-gpui）的发布前校验。

不访问网络、不调用 cargo 之外的工具，适合在 CI 里跑：
- 三个 crate 都在 workspace members 里
- 必需清单字段齐全（description / license / repository / readme，且 README 文件存在）
- keywords ≤ 5、categories 非空
- 内部路径依赖 **必须带 version**（否则发布到 crates.io 后解析不到）
- 发布顺序正确：xdoc-gpui 依赖 xdoc-model，xdoc-model 依赖 findx2-pinyin
- xdoc-gpui 精确 pin gpui-kit，且与源码里的 GPUI_KIT_VERSION 一致
- 版本与 workspace version 一致（成员必须继承）

用法：python scripts/check_xdoc_publish.py [--root .]
退出码非 0 = 有阻塞发布的问题。
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path

# 发布顺序 = 依赖顺序（先发的必须在前）
PUBLISH_ORDER = ["findx2-pinyin", "xdoc-model", "xdoc-gpui"]

# 每个 crate 依赖链上必须出现的内部 crate
EXPECTED_INTERNAL_DEPS = {
    "findx2-pinyin": [],
    "xdoc-model": ["findx2-pinyin"],
    "xdoc-gpui": ["xdoc-model"],
}

REQUIRED_FIELDS = ["description", "license", "repository", "readme"]


def load_manifest(path: Path) -> dict:
    return tomllib.loads(path.read_text(encoding="utf8"))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=".")
    args = parser.parse_args()
    root = Path(args.root).resolve()

    errors: list[str] = []
    workspace = load_manifest(root / "Cargo.toml")
    ws_version = workspace["workspace"]["package"]["version"]
    members = workspace["workspace"]["members"]

    def member_path(name: str) -> Path:
        for m in members:
            candidate = root / m
            if candidate.is_dir():
                data = load_manifest(candidate / "Cargo.toml")
                if data.get("package", {}).get("name") == name:
                    return candidate
        raise SystemExit(f"找不到 workspace 成员: {name}")

    manifests: dict[str, dict] = {}
    lib_versions: dict[str, str | None] = {}
    for name in PUBLISH_ORDER:
        crate_dir = member_path(name)
        data = load_manifest(crate_dir / "Cargo.toml")
        manifests[name] = data
        pkg = data["package"]

        # 库版本必须**独立于 App**（显式 x.y.z），且三个库彼此一致：
        # 库按自己的语义版本走（0.1.0 起步），不跟 App 的 2.7.x 发布节奏绑定。
        version = pkg.get("version")
        if version == {"workspace": True}:
            errors.append(
                f"{name}: 库版本不能继承 workspace（会跟 App 版本绑死），请显式写 version = \"x.y.z\""
            )
            lib_versions[name] = None
        elif not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
            errors.append(f"{name}: package.version 必须是显式 semver（当前 {version!r}）")
            lib_versions[name] = None
        else:
            lib_versions[name] = version

        # 必需字段
        for field in REQUIRED_FIELDS:
            if not pkg.get(field):
                errors.append(f"{name}: 缺少发布必需字段 {field}")
        readme = pkg.get("readme")
        if readme and not (crate_dir / readme).is_file():
            errors.append(f"{name}: readme 指向的文件不存在: {readme}")

        # crates.io 的硬限制
        keywords = pkg.get("keywords") or []
        if len(keywords) > 5:
            errors.append(f"{name}: keywords 最多 5 个（当前 {len(keywords)}）")
        if not pkg.get("categories"):
            errors.append(f"{name}: categories 不能为空（否则 crates.io 分类缺失）")
        description = pkg.get("description") or ""
        if len(description) > 2048:
            errors.append(f"{name}: description 过长")

        # 内部依赖：必须带 version，否则发布后无法解析
        deps = data.get("dependencies", {})
        for dep_name in EXPECTED_INTERNAL_DEPS[name]:
            dep = deps.get(dep_name)
            if dep is None:
                errors.append(f"{name}: 缺少内部依赖 {dep_name}")
                continue
            if not isinstance(dep, dict) or not dep.get("version"):
                errors.append(
                    f"{name}: 内部依赖 {dep_name} 必须同时写 version 和 path（发布后 path 失效）"
                )
            if not dep.get("path"):
                errors.append(f"{name}: 内部依赖 {dep_name} 缺 path（本地开发会解析不到）")

    known = [v for v in lib_versions.values() if v]
    lib_version = known[0] if known else None
    if len(set(known)) > 1:
        errors.append(f"三个库版本必须一致，当前: {lib_versions}")
    if lib_version is None:
        errors.append("无法确定库版本（三个库都没有显式 semver version）")
        lib_version = "?"

    # 内部依赖版本必须等于库版本（bump 时忘了改 = 发布事故：xdoc-model 会依赖旧版本）
    for name in PUBLISH_ORDER:
        deps = manifests[name].get("dependencies", {})
        for dep_name in EXPECTED_INTERNAL_DEPS[name]:
            dep = deps.get(dep_name)
            if isinstance(dep, dict) and dep.get("version") and dep["version"] != lib_version:
                errors.append(
                    f"{name}: 内部依赖 {dep_name} 的 version ({dep['version']}) "
                    f"与库版本 ({lib_version}) 不一致——bump 库版本时同步改这里"
                )

    # 发布顺序：反向依赖不能出现（xdoc-gpui 不能被更早的 crate 依赖）
    for name in PUBLISH_ORDER:
        for dep_name in EXPECTED_INTERNAL_DEPS[name]:
            if PUBLISH_ORDER.index(dep_name) > PUBLISH_ORDER.index(name):
                errors.append(f"{name} 依赖 {dep_name}，但发布顺序把它排在后面")

    # gpui-kit 精确 pin + 源码常量一致
    gpui = manifests["xdoc-gpui"]["dependencies"].get("gpui-kit")
    pin = gpui.get("version") if isinstance(gpui, dict) else gpui
    if not isinstance(pin, str) or not pin.startswith("="):
        errors.append(f"xdoc-gpui: gpui-kit 必须精确 pin（=X.Y.Z），当前 {pin!r}")
    else:
        lib = (member_path("xdoc-gpui") / "src" / "lib.rs").read_text(encoding="utf8")
        m = re.search(r'GPUI_KIT_VERSION: &str = "([^"]+)"', lib)
        if not m:
            errors.append("xdoc-gpui: src/lib.rs 缺少 GPUI_KIT_VERSION 常量")
        elif "=" + m.group(1) != pin:
            errors.append(
                f"xdoc-gpui: Cargo.toml pin ({pin}) 与 GPUI_KIT_VERSION (={m.group(1)}) 不一致"
            )

    # 渲染器不得反向依赖宿主（防止将来又把业务代码塞回去）
    for name in ("xdoc-model", "xdoc-gpui"):
        crate_dir = member_path(name)
        for rs in crate_dir.rglob("*.rs"):
            text = rs.read_text(encoding="utf8", errors="ignore")
            if "findx2-gui-native" in text or "findx2-service" in text:
                errors.append(f"{name}: {rs.relative_to(root)} 里引用了宿主 crate（应保持零业务依赖）")


    print(f"app version       = {ws_version}（库版本独立，不继承）")
    print(f"lib version       = {lib_version}")
    print("publish order     = " + " -> ".join(PUBLISH_ORDER))
    if errors:
        print("\nfailures:")
        for e in errors:
            print("  [FAIL] " + e)
        return 1
    print("\n[OK] 三个 crate 的发布元数据、依赖链、发布顺序、gpui-kit pin 全部通过")
    return 0


if __name__ == "__main__":
    # Windows CI 的默认 stdout 编码是 cp1252，打印中文会 UnicodeEncodeError；强制 UTF-8。
    for _stream in (sys.stdout, sys.stderr):
        if hasattr(_stream, "reconfigure"):
            _stream.reconfigure(encoding="utf-8", errors="replace")
    sys.exit(main())

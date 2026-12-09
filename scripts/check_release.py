"""Local version consistency and fail-closed publication gate. No network/writes."""
import argparse, json, re, sys, tomllib
from pathlib import Path
ROOT = Path(__file__).resolve().parents[1]
def validate(root=ROOT, expected=None, require_ready=False):
    errors=[]
    workspace=tomllib.loads((root/'Cargo.toml').read_text(encoding='utf8'))
    version=workspace['workspace']['package']['version']
    if expected and expected != version: errors.append(f'tag/input {expected} != workspace {version}')
    # 可复用库（findx2-pinyin / xdoc-model / xdoc-gpui）按自己的语义版本走
    # （0.1.0 起步），不跟 App 版本绑定；其余成员必须继承 workspace 版本。
    LIB_CRATES={'findx2-pinyin','xdoc-model','xdoc-gpui'}
    lib_versions=set()
    for member in workspace['workspace']['members']:
        data=tomllib.loads((root/member/'Cargo.toml').read_text(encoding='utf8'))
        pkg=data['package']
        if pkg['name'] in LIB_CRATES:
            v=pkg.get('version')
            if not isinstance(v,str) or not re.fullmatch(r'\d+\.\d+\.\d+',v):
                errors.append(f'{member}: library crate must use explicit semver version, got {v!r}')
            else:
                lib_versions.add(v)
            continue
        if pkg['version'] != {'workspace':True}: errors.append(f'{member}: must inherit workspace version')
    if len(lib_versions)>1: errors.append(f'library crates disagree on version: {sorted(lib_versions)}')
    # Tauri removed in 2.5.9 (gui/ deleted): version truth is workspace
    # Cargo.toml + installer iss default only.
    iss=(root/'installer/FindX.iss').read_text(encoding='utf8')
    if not re.search(r'#define MyAppVersion "'+re.escape(version)+'"',iss): errors.append('installer version mismatch')
    native=tomllib.loads((root/'crates/findx2-gui-native/Cargo.toml').read_text(encoding='utf8'))
    if 'pinyin' not in native['features']['default']: errors.append('native default pinyin disabled')
    # 2.5.3 is the sealed payload: its plan and gates stay mandatory.
    # 2.5.5 and later tags build from this source. They must not require
    # release/<version>.json or the 2.5.3 seal lock.
    plan_path=root/'release'/f'{version}.json'
    if plan_path.exists():
        plan=json.loads(plan_path.read_text(encoding='utf8'))
        if plan['version'] != version or plan['windows_gui'] != 'native': errors.append('release plan version/backend mismatch')
        if require_ready:
            blocked=[g['id'] for g in plan['gates'] if g['required'] and not g['passed']]
            if not plan['publish_ready']: errors.append('publish_ready=false: local candidate only')
            errors.extend('unpassed upgrade gate: '+g for g in blocked)
    elif version == '2.5.3':
        errors.append('sealed 2.5.3 release plan is missing')
    return version,errors
if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('--expected-version');p.add_argument('--require-ready',action='store_true');a=p.parse_args()
    version,errors=validate(expected=a.expected_version,require_ready=a.require_ready)
    print(json.dumps(dict(version=version,ok=not errors,errors=errors),indent=2))
    sys.exit(bool(errors))

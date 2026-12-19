# FindX 只读插件（X10 最小版）

## 目录约定

```
%APPDATA%\FindX\plugins\
  demo\
    plugin.json
    plugin.cmd
```

## plugin.json

```json
{
  "name": "demo",
  "version": "1.0.0",
  "description": "示例只读插件",
  "command": "cmd.exe",
  "args": ["/C", "plugin.cmd"],
  "permissions": ["read"]
}
```

- `permissions` 只允许 `"read"`；声明其它权限或空数组会被拒绝加载。
- 进程启动时清空继承环境变量（仅保留解释器定位所需变量），工作目录固定为插件目录，stdout 只允许输出 JSON-RPC 行，stderr 被丢弃。

## 协议

每行一条 JSON-RPC 2.0：

1. 宿主启动后请求 `tools/list`，插件返回 `{"result":{"tools":[{"name":"echo","description":"...","inputSchema":{...}}]}}`。
2. 工具注册为 `plugin_<插件名>_<工具名>`，只读级别。
3. 调用时宿主发送 `{"id":N,"method":"tools/call","params":{"name":"echo","arguments":{...}}}`，插件返回 `{"result":{"content":[{"type":"text","text":"..."}]}}`；文本为 JSON 时解包为结构化值。

超时 10 秒，超时或进程退出后该插件永久失效并返回错误。

## 使用

```
findx2 mcp --list-tools --plugins-dir D:\plugins
findx2 mcp --plugins-dir D:\plugins
```
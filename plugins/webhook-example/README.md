# HamLogPost Wasm 插件开发示例（`webhook-example`）

本目录展示如何编写一个运行在 HamLogPost `Wasmtime` 沙箱中的第三方网站推送插件（遵循 [03-plugin-api-spec.md](../../docs/03-plugin-api-spec.md) ABI v1）。

## 编译步骤

```bash
rustup target add wasm32-unknown-unknown
cd plugins/webhook-example
cargo build --release --target wasm32-unknown-unknown
```

编译产物位于：
`target/wasm32-unknown-unknown/release/webhook_example.wasm`

## 安装与测试

1. 将 `.wasm` 文件复制到 `desktop-cpui` 程序同级 `plugins/` 目录；
2. 打开 HamLogPost → **站点插件** → 点击右上角 **“扫描 plugins/ 目录”**；
3. 在弹出的外部插件卡片上点击 **“配置凭据”**，填入例如：
   ```json
   {"url": "https://httpbin.org/post"}
   ```
4. 点击 **“测试连通”** 或切换为 **“自动推送”** 即可使用。

# 虚拟扩展显示器驱动（Virtual-Display-Driver / MttVDD）

Windows 被控端在 iPad 扫码无线扩展副屏或跨机 1:1 虚拟扩展副屏模式下，通过微软用户态间接显示驱动框架（`IddCx` / UMDF）按需挂载虚拟显示器（见 `src/host/vdisplay.rs`）。

| 文件 | 说明 |
|---|---|
| `MttVDD.cat` / `MttVDD.dll` / `MttVDD.inf` | 已签名的 `IddCx` 用户态虚拟显示驱动文件。**不提交**：打包前由 `client/scripts/fetch-vdd-win.mjs` 下载并核对 SHA-256（`tauri.windows.conf.json` 的 `beforeBundleCommand`） |
| `vdd.nsh` | 构建脚本自动生成，告知 `windows/hooks.nsh` 随安装包打入 `vdd\` 目录。**不提交** |
| `LICENSE.txt` | Virtual-Display-Driver 的 MIT 许可证，随安装包放入 `vdd\` 目录 |

- 项目：Virtual-Display-Driver，<https://github.com/VirtualDrivers/Virtual-Display-Driver>，MIT 许可
- 版本：`26.12.3`（`VirtualDisplayDriver-x64.Driver.Only.zip`）
- SHA-256：`9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066`
- 签名：SignPath Foundation（GlobalSign Code Signing Root R45 信任链）

## 按需挂载与零残留机制

- **安装 / 静默升级时零屏幕闪烁、零幽灵屏幕**：`airhand.exe --install` 仅将发布者证书导入本机 `TrustedPublisher` 并调用 `pnputil /add-driver` 将驱动预置到系统驱动库（不创建常驻设备节点）。平时桌面上绝不会多出任何虚拟屏幕。
- **连接时动态挂载、断开即自动卸载**：仅当 iPad 无线扩展副屏或远控端请求虚拟扩展屏时，被控端通过 Windows `SwDeviceCreate` 创建与句柄生命周期绑定的软件设备句柄（`HSWDEVICE`）；会话断开、关闭副屏乃至进程异常退出时，内核自动关闭句柄并热拔出虚拟显示器，绝不残留。

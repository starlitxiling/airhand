# 手柄驱动（usbip-win2）

控制端的手柄插到 Windows 被控端上要用到 usbip-win2 的驱动（见 `src/host/gamepad.rs` 和
[airhand-dock](https://github.com/sqlpxc/airhand-dock)）。Windows 安装包带着它的安装程序，安装时问用户要不要装
（见 `windows/hooks.nsh`），用户不用自己去下载。

| 文件 | 说明 |
|---|---|
| `usbip-win2-setup.exe` | usbip-win2 的安装程序，原样取自发布包。**不提交**：打包前由 `client/scripts/fetch-usbip-win2.mjs` 下载、核对 SHA-256（`tauri.windows.conf.json` 的 `beforeBundleCommand`，`npm run tauri build` 时自动运行） |
| `usbip-win2.nsh` | 同一个脚本生成，告诉 `hooks.nsh` 带的是哪个版本。**不提交** |
| `LICENSE.txt` | usbip-win2 的许可证（BSD 2-Clause），装在安装目录的 `usbip\` 里 |

- 项目：usbip-win2，<https://github.com/vadimgrn/usbip-win2>，BSD 2-Clause 许可
- 版本：0.9.8.1 发布里的 `USBip-0.9.8.1-x64.exe`（Inno Setup 安装程序，约 25 MB，里面带着 VC++ 运行库）
- SHA-256：`38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a`
- 签名：安装程序是 OSSign 签的（Cloudyne Systems (Scheibling Consulting AB)），里面的驱动有微软的签名（WHLK / attestation），
  安装时 Windows 不会问是否信任发布者。只带 x64 的：Airhand 的 Windows 版只有 x64

## 安装包怎么用它

- 这台电脑没装 usbip-win2（看它的卸载信息，`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{199505b0-b93d-4521-a8c7-897818e0205a}_is1`）、
  是 x64 的 Windows 10 1903（build 18362）以上：交互安装时问一次要不要装（两种安装方式都问；仅为我安装时装它要管理员权限，
  Windows 会弹出确认）。静默（`/S`）、被动（`/P`，自动更新用的）安装不问、不装，命令行里加了 `/USBIP` 就不问直接装
- 装的时候把它解压到临时目录，运行
  `usbip-win2-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /COMPONENTS=main,client`：
  只装驱动和命令行工具（不装图形界面、SDK、调试符号），不重启。它装的时候所有 USB 设备会断开一下再恢复；
  它自己说装完要重启，Airhand 不替用户重启
- 已经装了（不管是谁装的、哪个版本）就不动它。卸载 Airhand 时也不动：它是单独的程序，在"设置 → 应用"里卸载
- 打包时没有 `usbip-win2-setup.exe`（例如本机构建时下载不了）：安装包不带它，安装时也不问

## 更新

1. 在 [Releases](https://github.com/vadimgrn/usbip-win2/releases) 里找到新版本的 `USBip-<版本>-x64.exe`，
   记下 GitHub 显示的 SHA-256（或者下载下来 `Get-FileHash`），确认签名：
   ```powershell
   Get-AuthenticodeSignature .\USBip-<版本>-x64.exe | Format-List Status, SignerCertificate
   ```
2. 改 `client/scripts/fetch-usbip-win2.mjs` 里的 `VERSION` 和 `SHA256`，运行一次 `node scripts/fetch-usbip-win2.mjs`（在 `client/` 里）
3. 看一下新版本的 `userspace/innosetup/setup.iss`：组件名（`main`、`client`）、命令行参数、AppId（卸载信息的键名）变了的话
   跟着改 `hooks.nsh`；许可证变了的话替换 `LICENSE.txt`
4. airhand-dock 要认得新版本的驱动接口（它的 README 里有支持的版本；认不得时会退回调用 `usbip.exe`）

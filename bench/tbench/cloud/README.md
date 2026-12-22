# 在云端沙箱里跑 Terminal-Bench

`run-cloud.sh` 让 `d1vd` 在只能经 HTTPS 代理出网的云端容器里跑 Terminal-Bench 2.0 冒烟（10 个轻量任务）。
本机（有 Docker Desktop、可直连外网）用上一级的 `run_smoke.sh` 即可。

## 云端遇到的问题和解法

| 现象 | 原因 | 解法 |
|---|---|---|
| `GLIBC_2.38 not found`，Agent 没启动，得分 0 | 在云端宿主（glibc 2.39）编译的 `d1vd`，任务镜像 python:3.13-slim-bookworm 只有 2.36 | 在 `rust:1-bookworm` 容器里编译；bookworm 版在 ubuntu:24.04 镜像里也能运行 |
| 验证脚本 `apt-get install curl` 失败，`uvx: command not found`，得分 0 | 验证脚本每题都要 apt 装 curl、再从 astral.sh 装 uv；容器内连不上代理，apt 明文 http 经代理返回 405 | 任务容器用 `network_mode: host`，挂代理 CA，apt 源改 https 并走代理 |
| apt 报 `CaInfo option: Error while reading file` | apt 以 `_apt` 用户下载，读不了 `/root/.ccr/` | CA 挂到 `/etc/ssl/ccr-ca.crt` |
| 重启后 `Connection refused 127.0.0.1:<端口>` | 会话重启后代理端口会变 | 配置每次运行按 `$HTTPS_PROXY` 重新生成，不写死端口 |
| 模型返回 `missing API key` | 密钥由代理按环境注入，切换环境后失效 | 在会话当前环境里保存 `pai.d1v.ai` 的密钥；脚本只传占位值 `proxy-injected` |

## 云端环境需要放行的域名

`pai.d1v.ai`（有密钥）、`deb.debian.org`、`security.debian.org`、`astral.sh`、`releases.astral.sh`。
Docker Hub 匿名拉取有限流（429），任务镜像（`alexgshaw/*`）首次拉下来后会缓存在本地。

## 注意

- 验证脚本由数据集自带，没有改动；这里只是让它在沙箱里能联网。
- 工作进程重启后 Docker 守护进程会停，要重新 `dockerd &`。

# Payload Dumper Next

> 基于 [rajmani7584/Payload-Dumper-Android](https://github.com/rajmani7584/Payload-Dumper-Android) v5.2 的二次开发版本。
> 目标只有一个：**把解包成功率拉上去，把解包耗时拉下来。**

在手机上直接解 `payload.bin` / OTA 压缩包，导出 `boot`、`init_boot`、`vendor_boot`、`system`、`vendor`、`super` 等分区镜像。不需要电脑，不需要 root。

包名改为 `com.payloaddumper.next`，**可以和官方版共存**，方便 AB 对比成功率。

---

## 一、这一版修了什么

上游 v5.2 的 Rust 核心在实现上有几处硬伤，直接对应"提取慢、失败多"两个症状：

| # | 问题 | 上游表现 | 本版处理 |
|---|------|----------|----------|
| 1 | `dst_extents` 只取第一段 | 一个 op 被拆成多段 extent 时只写第一段，随后报 `Mismatched data size` 直接失败 | 按 extent 逐段写入，段与段之间用 `start_block` 精确定位 |
| 2 | 忽略 `start_block` | 只能顺序追加写，payload 一旦有空洞或乱序 op 整张镜像就错位，最后哈希校验必炸 | proto 补上 `start_block`，用 `pwrite` 按块偏移写 |
| 3 | 读数据不保证读满 | 短读直接进解压器，产出被截断，随机报哈希不符 / 大小不符 | 统一改为 `read_exact` |
| 4 | 单分区单线程 | 解一个 3 GB 的 `system.img` 全程一个核在跑，xz 解压是 CPU 密集型，慢得肉眼可见 | 生产/消费线程池：主线程读，N 个线程并行解压 + 并行落盘 |
| 5 | 解包后重读整盘算哈希 | 用 **4096 字节**当缓冲区把整个镜像再读一遍，2 GB 镜像光校验就是几十秒 | 缓冲提到 1 MiB；元数据无哈希时跳过校验而不是判失败 |
| 6 | 元数据缺分区哈希即失败 | 部分厂商 payload 不写 `new_partition_info.hash`，明明解出来了却标红 FAILED | 空哈希视为"无校验信息"，正常完成 |
| 7 | 忽略用户的缓冲设置 | `dump` 内部走 `PayloadDumper::new()`，用的是硬编码 256 KiB，设置里的 4 MB 完全不生效 | 把 session 的 `buf_size` 传进解包任务 |
| 8 | 取消按钮没接线 | `active_task` 从来没插入过任务句柄，取消永远返回 `No active task found` | 任务句柄入表，取消能真正中断 |
| 9 | 校验开关不落盘 | `updateAndSave()` 漏写 `VERIFY_HASH_KEY`，重启就退回默认 | 补上持久化 |
| 10 | 默认并发与新架构不匹配 | 分区并发 4，叠加分区内并行会严重超订 | 默认分区并发 2，线程数按 `核心数 / 并发` 自动分配（上限 8） |

另外把 `build.rs` 改成 **protoc 可选**：没有 protoc 的机器直接用仓库里已生成的绑定，CI 也不用再额外装 protobuf 编译器。

## 二、性能预期

以 8 核机 + UFS 为例（同一份全量包）：

- **单个大分区**：并行度 4，xz 解压吞吐能压满 3~4 个核，`system.img` 这类从"十几分钟"降到"几分钟"量级。
- **校验阶段**：1 MiB 缓冲替代 4 KiB，SHA-256 从 I/O 等待变成计算受限，通常快 20 倍以上。
- **多个小分区**：分区并发 2 + 分区内并行，总线程数贴着核心数走，不再有空转。

具体倍数取决于包内 op 分布：op 越多、单 op 越大，并行收益越明显；全是未压缩 `REPLACE` 的包本身不吃 CPU，瓶颈在存储。

## 三、安装

1. 到 [Releases](https://github.com/27468846/Payload-Dumper-Next/releases) 下载 `PayloadDumper-v*.apk`。
2. 直接安装，授予"所有文件访问权限"。
3. 选 `payload.bin` 或整个 OTA zip，勾选要导出的分区。

签名：RSA 4096，v1 + v2 + v3 全开。

## 四、构建

### CI（推荐）

推送 tag 即出包：

```bash
git tag v5.3-next.2
git push origin v5.3-next.2
```

`.github/workflows/release.yml` 会装 Rust + Android NDK + JDK 21，跑 `cargo ndk`、`assembleRelease`、用仓库 Secrets 里的 keystore 签名，再自动发 Release。

需要的 Secrets：

| Secret | 说明 |
|--------|------|
| `KEYSTORE_BASE64` | `.jks` 文件的 base64 |
| `KEY_ALIAS` | 密钥别名 |
| `KEYSTORE_PASSWORD` | keystore 口令 |
| `KEY_PASSWORD` | key 口令 |

### 本地

```bash
# 1. Rust 核心
rustup target add aarch64-linux-android armv7-linux-androideabi
cargo install cargo-ndk
cd lib/payload-dumper-android-rs && ./build.sh

# 2. APK
./gradlew assembleRelease
```

要求：JDK 21、Android SDK（compileSdk 37）、NDK 30.0.15729638、Rust 1.97+。

## 五、已知限制

- **增量包（delta payload）仍不支持**：`SOURCE_COPY` / `SOURCE_BSDIFF` / `ZUCCHINI` 需要旧镜像做 base，本版只保证"检测到并明确报错"。
- **远程 URL 仍是顺序读**：没做 HTTP Range 并发下载，网络包速度受带宽限制，线程池会自动退化为单线程。
- `REPLACE_ZSTD` 已支持；`LZ4DIFF`、`PUFFDIFF` 这类增量专用类型依旧报不支持。
- 分区内线程数按"op 数 × 每线程 8 MiB"限制，极小分区（如 `dtbo`）不会开线程池，避免线程开销大于收益。

## 六、许可证与署名

沿用上游 **GPL-3.0-only**：可自由使用、修改、分发，但分发衍生版本时必须同样开源并保留原作者署名。

- 原始项目：<https://github.com/rajmani7584/Payload-Dumper-Android>（作者 Rajmani Kumar）
- update_engine 元数据定义：<https://github.com/google/ota-analyzer>
- 解包思路参考：<https://github.com/ssut/payload-dumper-go>

仅供个人备份、ROM 研究与设备维护使用，请勿用于分发受版权保护的厂商镜像。
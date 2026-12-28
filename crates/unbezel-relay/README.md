# Unbezel UDP 中继服务器（`unbezel-relay`）

提供两套运行模式：

1. **`unbezel-relay node`（生产多核公网中继节点）**：支持 IPv4/IPv6、多核 Share-Nothing 分片（按账号哈希至独立工作线程，热路径零跨核锁、零堆分配）、`UBRC` 60 B 对称 1-RTT 无状态回程地址验证与 NAT 漂移重绑、TLS 1.3 控制面与多租户设备信令（`POST /v1/rendezvous`、`POST /v1/revoke`、管理员 `POST /v1/grants` / `DELETE /v1/grants/{id}` / `DELETE /v1/accounts/{id}`）以及 Prometheus `/metrics`。
2. **`unbezel-relay serve`（第一阶段本机回环原型）**：仅监听 `127.0.0.1`，经私有 stdin 管道读取静态配置，用于回环集成测试和性能对照。

## 生产部署与真机跨网测试

```sh
# 1. 生成高熵令牌文件（禁止通过命令行参数传密钥）
mkdir -p /etc/unbezel-relay /var/lib/unbezel-relay/tls
cat > /etc/unbezel-relay/tokens.conf <<EOF
admin:$(unbezel-relay gen-token)
1:$(unbezel-relay gen-token)
EOF
chmod 600 /etc/unbezel-relay/tokens.conf

# 2. 启动生产多核节点（systemd 模板见 scripts/linux/unbezel-relay.service）
unbezel-relay node \
  --udp-listen 0.0.0.0:44780 \
  --public-host <PUBLIC_IP_OR_HOST> \
  --control-listen 0.0.0.0:44781 \
  --metrics-listen 127.0.0.1:9100 \
  --workers 1 \
  --token-file /etc/unbezel-relay/tokens.conf \
  --tls-self-signed-dir /var/lib/unbezel-relay/tls

# 3. 两台真机跨网验证（分别先查各自 64 位指纹）
unbezel-cli net relay-id --name mac
unbezel-cli net relay-id --name win

# 真机 A（响应端）：
unbezel-cli net relay-listen --control <HOST>:44781 --tls-pin <TLS_SHA256> --token <ACCT_TOKEN> --name mac --peer-fp <WIN_FP>
# 真机 B（发起端，测 RTT 与并发大文件吞吐）：
unbezel-cli net relay-connect --control <HOST>:44781 --tls-pin <TLS_SHA256> --token <ACCT_TOKEN> --name win --peer-fp <MAC_FP> --pings 100 --bulk-mb 4
```

- [生产节点集成测试](tests/production_node.rs)拉起 2-worker `RelayServer` + TLS 1.3 + 双独立账号，验证错误证书指纹/错误令牌拒收、跨账号撤权隔离、`UBRC` 回程验证、双向 `PersonalLink::Resume` + `PersonalSpace::admit` + 键鼠/截图/256 KiB 文件校验、在线撤权断流与 Prometheus `/metrics`。

## 本机复现与压测

在仓库根目录运行。第一条命令自动生成临时证书、启动独立转发进程、运行测试并清理数据。后两条命令分别构建独立进程和压测程序。

```sh
cargo test --locked -p unbezel-relay-proto -p unbezel-relay -- --nocapture
cargo build --release --locked -p unbezel-relay
cargo run --release --locked -p unbezel-relay --example throughput -- 1200 100000 30
```

- [会话集成测试](tests/session.rs)用两个测试账号、四个本机客户端和模拟平台，刻意复用两组设备名。先在各自空间配对，再关闭直连端点。双方通过中继恢复 QUIC，完成名册准入、数据报探测、双向状态查询、模拟点击和打字、PNG 截图及每组 256 KiB 随机文件的逐字节校验。关闭中继后连接必须中断。另测只有短码、同账号未配对和已暂停的设备，以及超长包、租期到期和父进程提前关闭输出管道。
- [路由测试](tests/router.rs)检查跨账号、错误来源、重复地址或方向密钥、过期、乱序、重放、配额与发送失败。分配计数覆盖满表初始化、稳态转发、限流和丢弃。
- [吞吐程序](examples/throughput.rs)的参数依次为内层包长、目标包速率、持续秒数，以及可选的并发发包线程数 `[senders]`（默认 `1`，上限 `16`）。包长为 1 到 1200 B，包速率为 0 到 500 万，时长为 1 到 1800 秒。设为 `1200 0 30` 可只跑往返探测。改成 `64 100000 30` 可测小包；加上第 4 个参数（如 `1200 500000 5 4`）可由多路发包/收包线程饱和单个中继工作核。

## 转发路径

1. 参照测试里的 `Relay::start`，父进程先为每个方向绑定独立 UDP 端口并生成独立随机密钥。启动 `unbezel-relay serve`，通过私有 stdin 管道写入一行 [Config](src/lib.rs) JSON，含换行最多 4 MiB。首行 stdout 返回监听地址。继续保持管道打开，EOF、再写一个字节或统一租期到达都会结束服务，最后一行返回汇总统计。密钥只经私有管道传给进程，禁止打印配置或放入命令行。独立进程不再启动 Tokio 运行时，由主线程直接运行同步转发循环。
2. 每批最多 4096 条双向通道，租期 1 到 3600 秒。启动时校验每对设备属于同一账号，同一指纹不能属于多个账号，来源地址和方向密钥不能复用。每个账号独立计算包速率、字节速率及总出站额度，同一账号所有通道与方向共享额度。速率桶最多积累一秒。发送失败仍消耗速率预算，退还总字节额度。统计按内层 UDP 载荷计算。
3. [设备上行封装](../unbezel-relay-proto/src/lib.rs)使用大端序，依次为 `UBR3`、32 位代次、64 位通道号、64 位序号、1 到 1200 B 载荷、16 B 截断 HMAC-SHA256-128 标签（固定开销 40 B，`MAX_PACKET = 1240`）。标签覆盖头部与载荷，按常量时间校验。每方向独立维护 128 个序号的滑动窗口。重启和换代必须重新发放密钥。验签通过后才更新窗口。下行只发送原始内层包，收端固定中继来源，并用设备间 QUIC 验证内容。
4. [工作线程](src/worker.rs)通过 `Worker::run_blocking` / `Worker::run_blocking_with_wake` 运行同步 UDP 循环（同时保留异步 `Worker::run` 兼容层），按 `7 MiB -> 6 MiB -> 4 MiB -> 2 MiB -> 1 MiB` 级联调优收发套接字缓冲。每轮先批量接收（macOS `recvmsg_x` / Linux `recvmmsg`+GRO，最多 64 个槽位），再通过 `Router::prepare_forward_ns` 零拷贝批量验签、防重放与扣减限流，最后按目标分组保序发送（macOS `sendmsg_x`、Linux UDP GSO + 零拷贝 `sendmmsg`），并在发送失败时逐包精确退还总字节额度。空闲时使用 `rustix::event::poll`（Unix 配合 `std::io::pipe` 唤醒管道）实现 0% 空闲 CPU 与精确租期退出。没有用户态积压队列、逐包任务、数据库、业务解码或文件落盘。另一个线程阻塞等待控制管道关闭。
5. [客户端适配器](../unbezel-transport/src/quic/relay.rs)要求已有完整指纹，按双方指纹顺序确定拨号方，只允许 `PersonalLink::Resume`。使用独立套接字、级联缓冲调优、批量 `quinn-udp` 接收、零分配 GSO 分段封装发送、单条 QUIC、固定 1200 B 内层 MTU。调用者还须在双方执行 `PersonalSpace::admit`，成功后才交给 Hub。会话须单独关闭。控制、截图和文件复用该连接。实时 USP 画面需要独立的媒体路径，当前拒绝启动，以免把节点地址当作设备地址。

## 读懂压测结果

压测把同一套转发逻辑放在独立线程上。一个账号通过 `1..=16` 条并发电路持续单向发包，另一个账号以约 1 kHz 往返发送 8 B 探测包。两者都经过实际 UDP 收发、验签、重放检查与限流。压测使用合成载荷，设备间 QUIC 的正确性由单独的进程集成测试验证。

- `sent` 和 `received` 只统计主流量。以接收端为准计算 `payload_mbps` 和 `lost`，结束时额外留 100 ms 排空。发包器落后超过 1 ms 时跳过积压，以实际包数为准。`relay.forwarded` 包含探测流量，表示操作系统已接受发送。`unforwarded_including_probes` 是两类已发送包数之和减去节点成功提交数，包含到达节点前的丢失。
- `probe_p99_us` 统计成功往返，需同时看 `probe_attempts` 和 `probe_received`。同一时刻只有一个探测在途，超时会降低实际频率。`dispatch_p99_us` 按固定步长抽样，从批次/包读出到提交发送，不含内核排队，1024 表示达到最高桶。
- `worker_cpu_cores` 用转发线程 CPU 时间除以施压时长，`kpps_per_core` 为收端实测每秒千包数除以工作核占用，仅在 macOS 和 Linux 输出。它包含少量启动及排空开销，不含发包器、接收端及独立内核线程。`route_struct_bytes` 只计路由结构本身。`receive_pool_bytes` 是用户态缓冲池大小，套接字缓冲上限另列，均不能当作整个进程的常驻内存。

### 本机样本

2026-12-28，Apple M4 Pro，macOS 27.2.1，Rust 1.100.1，Release 构建（`UBR3` 40 B 开销 + 扁平路由表 + macOS `fast-apple-datapath` `recvmsg_x`/`sendmsg_x` + `rustix::event::poll` 同步工作线程）：

- `1200 100000 3`：实收 99,529 包/秒（955.5 Mbit/s，0 丢包），工作线程 CPU 从 0.86–0.94 核降至 **0.67 核**（**148.6 kpps/核**），独立探测 2,932 / 2,932，往返 p99 从 1,034 µs 降至 **262 µs**，节点批次处理 p99 为 40 µs。
- `1200 135000 3`（单路/双路零丢包上限）：实收 **134.3–134.8 kpps**（**1,290–1,294 Mbit/s**，0 丢包）；`1200 150000 3` 饱和峰值达 **145.5 kpps**（**1,397 Mbit/s**，轻载主机峰值 149.2 kpps）。
- `64 100000 3`：实收 99,705 包/秒（51.0 Mbit/s，0 丢包），工作线程 CPU 从 0.81 核降至 **0.54 核**（**185.5 kpps/核**），独立探测 2,992 / 2,992，往返 p99 为 **171 µs**，节点处理 p99 为 27 µs；`64 160000 3` 单路/双路零丢包达 **159.2–159.4 kpps**，饱和峰值达 **169.2–188.7 kpps**。
- 独立 Release 进程（去除 Tokio 运行时，使用 `poll` + 唤醒管道）仅配置 1 条空闲通道，启动约 1.5 秒后 `ps` 采样 RSS 从 2.5 MiB 降至 **2.12 MiB**（2,176 KiB），空闲 CPU **0.0%**。

满表测试中，4096 条通道的建表过程累计申请 2,179,072 B（约 **532 B/通道**，较早期 6,520,872 B 降低 3.0 倍），单条路由结构为 **432 B**。本机共享接收池为 79,424 B（64 × 1,241 B），启用 GRO 或在 Windows 上时会使用更大的接收池。CPU 采样显示 macOS 回环饱和时约 92% 的工作核周期消耗在 XNU 内核 `lo0` 协议栈（`sendmsg_x` 66% + `recvmsg_x` 26%），HMAC-SHA256 占 7.6%，用户态转发逻辑不到 1%。

早期使用系统默认压测接收缓冲的 30 秒运行曾丢失 5948 个大包。保留收发两端的计数，避免以节点提交成功推断收端已收到。以上只是一组同机回环观测。上线前还需在独立 Linux 主机和真实网卡上验证持续吞吐、内核 GRO/GSO/`sendmmsg` 收益、混合流量、过载公平性和公网丢包。

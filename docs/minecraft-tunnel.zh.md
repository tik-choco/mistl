# 通过 MISTL 隧道与朋友使用 Minecraft Java 服务器

[English](minecraft-tunnel.md) · [日本語](minecraft-tunnel.ja.md) · 简体中文

本指南介绍如何在不修改服务器的前提下，让朋友通过 MISTL 的 TCP 隧道使用你现有的 Minecraft Java Edition 服务器。
主机（运行服务器的人）让服务器只在自己的电脑内监听，并用 `mistl tunnel serve` 把它发布到隧道。
玩家用 `mistl tunnel connect` 在自己的电脑上打开端口，再从 Minecraft 连接 `localhost`。

> [!IMPORTANT]
> **本指南尚未在真实的 Minecraft 上验证。** 命令已与当前 `mistl` 的实现核对，但还没有让 Minecraft 客户端和服务器
> 实际通过隧道连接过。目前也没有延迟或连接成功率的数据，因此本文不给出任何数值。请用[测量脚本](#测量脚本)测量，
> 并记录到[手动检查与结果记录](#手动检查与结果记录)。

不在范围内：

- **Bedrock Edition（基岩版）** 使用 UDP，不在本指南范围内。
- 不使用服务器 Mod、插件，也不修改服务器本身。
- 本仓库不包含、也不会自动下载 Minecraft 服务器。请自行从官方渠道获取，并在运行前自行阅读并同意
  [Minecraft EULA](https://aka.ms/MinecraftEULA)。

## 工作方式

```text
玩家的电脑                                            主机的电脑
Minecraft ─▶ 127.0.0.1:25565 ─▶ mistl ══ 隧道 ══▶ mistl ─▶ 127.0.0.1:25565 ─▶ Minecraft 服务器
           （connect 的监听）                  （每个连接都需批准）
```

- 服务器只监听 `127.0.0.1`，因此无法从局域网或互联网直接访问。
- 房间里的对方连接时，主机的 `mistl tunnel serve 25565` 会先等待主机批准该连接，再连接主机自己的 `127.0.0.1:25565`。
- 玩家的 `mistl tunnel connect <room> 25565:25565` 在玩家电脑的 `127.0.0.1:25565` 上监听，并把每个连接转发给房间里
  发布了 `tcp:25565` 的对方。
- 服务器会把所有经隧道的连接都视为来自 `127.0.0.1`，因此无法按 IP 地址区分玩家（`ban-ip` 等）。
  要限制可加入的人，可以使用 Minecraft 的白名单（`white-list`）。
- 请保持 `online-mode=true`。本指南不做任何削弱 Minecraft 认证的修改。
- 两台电脑能否连通取决于双方的网络环境。

## 准备

| | 主机 | 玩家 |
| --- | --- | --- |
| Minecraft | Java Edition 服务器（自行获取并同意 EULA）和用于测试的客户端 | Java Edition 客户端（与服务器版本相同） |
| MISTL | `mistl`（打开外部连接） | `mistl`（打开外部连接） |
| 联系方式 | 能私下交换房间和 Node ID 的方式（如私信） | 同左 |

## 主机

### 1. 让服务器只在本机监听

在服务器的 `server.properties` 中设置以下内容，然后重启服务器。

```properties
server-ip=127.0.0.1
server-port=25565
online-mode=true
```

在主机电脑上用 Minecraft 连接 `localhost`，确认服务器正在运行。有本仓库副本时，也可以用[测量脚本](#测量脚本)确认：

```sh
node scripts/minecraft-ping.mjs --count 3
```

### 2. 打开外部连接并启动隧道

```sh
mistl network on
mistl network status     # 等到 "state" 变为 "on"
mistl tunnel start
```

`mistl network on` 会为切换而重启守护进程。`tunnel start` 会加入已配置的房间（第一次会生成并保存一个房间）。

### 3. 查看房间并安全地交给对方

```sh
mistl tunnel room
```

会显示 `room: <room>`。只通过私信等非公开渠道把 `<room>` 发给你的玩家。

- 知道房间的任何人都能加入该房间并请求连接。不要把它放进直播画面、截图、公开帖子或论坛。
- 房间是一个短 ID，不是密钥。确认连接者身份要靠第 5 步的批准。
- 如果认为房间已泄露，用 `mistl tunnel room --new` 切换到新房间，并重新发送新 ID。
  切换后，用 `mistl tunnel ls` 确认 `tcp:25565` 的 serve 转发仍在。

### 4. 发布 25565 端口

```sh
mistl tunnel serve 25565
mistl tunnel ls
```

`serve` 会显示 `room: <room>` 和 `serving tcp:25565`。在 `tunnel ls` 中，`DIRECTION` 为 `serve`，`TARGET` 为
`tcp:25565`，`STATE` 为 `listening`。

### 5. 批准连接

玩家的 Minecraft 连接时，主机上会出现待批准项。

```sh
mistl tunnel status
```

输出（JSON）的 `pending_auth` 中逐条列出待批准项：

```text
"pending_auth": [
  { "id": <id>, "peer_id": "<node-id>", "forward_key": "tcp:25565",
    "target_addr": "127.0.0.1:25565", "proto": "tcp", "verified": true, "did": "<did>" }
]
```

1. 请玩家通过与房间相同的私下渠道，告诉你他们那边 `mistl tunnel status` 中的 `self_id`（自己的 Node ID）。
2. 确认 `peer_id` 与玩家的 `self_id` 一致。不一致或意料之外的连接请拒绝。
3. 批准或拒绝：

```sh
mistl tunnel approve <id>              # 只允许这次连接
mistl tunnel approve <id> --remember   # 允许，并记住这个对方
mistl tunnel deny <id>                 # 只拒绝这次连接
mistl tunnel deny <id> --remember      # 拒绝，并在以后自动拒绝
```

- **每个 TCP 连接** 都需要批准。Minecraft 显示服务器列表条目和加入（登录）时会分别建立连接，所以不加 `--remember`
  时每次都要批准。同一对方对同一转发同时发来的多个连接会合并为一条待批准项，一次批准即适用于所有等待中的连接。
- `--remember` 会把该对方（其 DID）与此转发（`tcp:25565`）的组合记入信任列表，以后的连接会自动允许。
  只有 `verified` 为 `true` 的对方会被记录。对 `verified` 为 `false` 的对方，批准只对本次有效，不会保存任何内容。
- 待批准项 180 秒后过期，并按拒绝处理。Minecraft 可能会更早放弃；批准后请在 Minecraft 中刷新服务器列表。
- 不要为此使用 `[tunnel] auto_accept`：它会自动允许房间里任何人的所有连接。
- 仪表盘（`mistl ui`）的隧道页面也可以查看和批准待批准的连接。

## 玩家

### 1. 安装 mistl

从 [Releases](https://github.com/tik-choco/mistl/releases/latest) 下载适合你系统的文件，解压后运行 `mistl install`
（复制到当前用户的位置，并启用登录时启动）。然后打开外部连接：

```sh
mistl network on
mistl network status     # 等到 "state" 变为 "on"
```

### 2. 连接隧道

使用从主机收到的房间。

```sh
mistl tunnel connect <room> 25565:25565
mistl tunnel ls
mistl tunnel status      # 把 self_id（你的 Node ID）告诉主机
```

- `25565:25565` 的意思是“在本机的 25565 端口监听，连接对方的 25565 端口”。
- `connect` 会显示 `connecting tcp:25565 (local port 25565)`。在 `tunnel ls` 中，`DIRECTION` 为 `connect`，
  `LISTEN` 为 `25565`。
- `connect` 会把隧道切换到 `<room>`。隧道一次只在一个房间里。
- 如果房间里有多个对方发布了 `tcp:25565`，用 Node ID 指定其中一个：`25565:25565@<peer-id>`。

### 3. 从 Minecraft 连接

1. 在 Minecraft Java Edition 中打开 **多人游戏**。
2. 选择 **添加服务器**，在 **服务器地址** 中输入 `localhost`，然后点击 **完成**（**直接连接** 也一样）。
3. 请主机批准。如果列表条目加载失败，批准后点击 **刷新**。
4. 选择服务器并加入。不加 `--remember` 时，加入时的连接也需要批准。

如果 `localhost` 不行，请试试 `127.0.0.1`。

### 4. 25565 端口被占用时

如果你电脑上的其他程序（比如你自己的 Minecraft 服务器）已经占用 25565 端口，`connect` 会失败并显示
`127.0.0.1:25565 is already in use by another program; choose a different port`。请改用其他端口监听：

```sh
mistl tunnel rm tcp:25565                  # 仅当之前的 connect 还在时
mistl tunnel connect <room> 25566:25565
```

在 Minecraft 中连接 `localhost:25566`。转发以对方的端口（`tcp:25565`）识别，所以更改本地端口前要先用 `rm` 移除旧转发；
否则 `connect` 会失败并显示 `forward already exists: tcp:25565`。

## 停止

| 操作 | 命令 | 效果 |
| --- | --- | --- |
| 移除转发 | `mistl tunnel rm tcp:25565` | 移除转发并从保存列表中删除。要再用需重新 `serve` / `connect`。 |
| 停止隧道 | `mistl tunnel stop` | 离开房间。转发仍被保存，下次 `mistl tunnel start` 时恢复。也会停止守护进程启动时的自动加入。 |
| 停止外部连接 | `mistl network off` | 停止 MISTL 的所有外部连接。 |

主机也照常停止 Minecraft 服务器。执行 `mistl tunnel start` 后，守护进程每次启动时隧道都会自动重新加入房间；
如不需要，请使用 `mistl tunnel stop`。

## 撤销批准

用 `--remember` 记录的允许（或拒绝）可以在隧道运行时从信任列表中移除。

```sh
mistl tunnel trust
mistl tunnel trust --revoke <peer_id>@<forward_key>
```

- `<peer_id>` 是 `mistl tunnel trust` 中 `PEER` 列的值（`--remember` 记录的对方 DID）。
- 在本指南中 `<forward_key>` 是 `tcp:25565`。如果 `TARGET` 列为空，请使用 `mistl tunnel status` 中 `trust` 的
  `forward_key`。
- 撤销对之后的新连接生效。要立即断开已建立的连接，用 `mistl tunnel rm tcp:25565` 移除转发，需要时再用
  `mistl tunnel serve 25565` 重新发布。

## 重新连接

- **Minecraft 断开时**：双方在 `mistl tunnel status` 中确认 `running` 为 `true`，且 `peers` 中有对方的 Node ID，
  然后从 Minecraft 重新连接。如果对方一直不在 `peers` 中，试试 `mistl tunnel stop` 再 `mistl tunnel start`
  （保存的转发会恢复）。
- **重启电脑或守护进程后**：如果外部连接已打开，且执行过 `mistl tunnel start`（没有执行 `tunnel stop`），
  守护进程启动时隧道会加入同一房间并恢复保存的转发。否则请执行 `mistl tunnel start`。
- 不加 `--remember` 时，每次重新连接都需要主机再次批准。

## 无法连接时

从上到下检查：

1. **服务器**：在主机电脑上，Minecraft 能否连接 `localhost`，或 `node scripts/minecraft-ping.mjs --count 1` 是否为 `ok`。
2. **外部连接**：双方 `mistl network status` 的 `state` 是否为 `on`。
3. **房间**：双方 `mistl tunnel status` 的 `running` 是否为 `true`，`room` 是否相同（私下核对）。
4. **能否看到对方**：双方的 `peers` 中是否有对方的 Node ID（`self_id`）。没有时稍等，或试试 `mistl tunnel stop`
   再 `mistl tunnel start`。某些网络环境下双方可能互相看不到。
5. **转发**：主机的 `mistl tunnel ls` 中是否有 `serve` 的 `tcp:25565`（`listening`），玩家是否有 `connect` 的
   `tcp:25565`（`LISTEN` 为所用端口）。`STATE` 为 `error` 时，查看 `mistl tunnel status` 中 `forwards` 的 `error`。
6. **批准**：主机的 `pending_auth` 中是否还有待批准项。玩家的 `forwards` 中，`awaiting_approval` 为 `true`
   表示在等主机批准，`denied_at_ms` 有值表示连接被拒绝。
7. **已记录的拒绝**：主机的 `trust` 中是否有对该对方的 `deny`。如有，按[撤销批准](#撤销批准)移除。
8. **通知**：`mistl tunnel status` 的 `notices` 和 `events` 中是否有错误或拒绝记录。
9. **端口**：玩家电脑上的 25565 端口是否被占用（[25565 端口被占用时](#4-25565-端口被占用时)）。
10. **Minecraft 版本**：客户端与服务器版本是否一致。

## 测量脚本

`scripts/minecraft-ping.mjs` 只需 Node.js，无需额外的包。请在本仓库根目录运行。
它使用 Minecraft Java 的 Server List Ping，多次测量以下数值：

- `connect_ms`：建立 TCP 连接所需时间
- `status_ms`：从 status 请求到响应（服务器信息 JSON）的往返时间
- `ping_ms`：从 ping 到 pong 的往返时间

```sh
node scripts/minecraft-ping.mjs                          # 对 127.0.0.1:25565 测 20 次（间隔 1 秒）
node scripts/minecraft-ping.mjs --port 25566 --count 50
node scripts/minecraft-ping.mjs --help
```

| 选项 | 默认值 | 含义 |
| --- | --- | --- |
| `--host` / `--port` | `127.0.0.1` / `25565` | 测量对象 |
| `--count` | `20` | 计划次数 |
| `--interval-ms` | `1000`（`--recover` 时为 `500`） | 两次尝试的间隔 |
| `--timeout-ms` | `5000`（`--recover` 时为 `3000`） | 单次尝试的时间上限 |
| `--max-bytes` | `262144` | 接受的最大数据包 |
| `--protocol-version` | `-1` | 握手时发送的协议号 |
| `--label` | 无 | 写入结果的名称（`direct`、`tunnel` 等；字母、数字和 `. _ -`，最多 32 个字符） |
| `--json` | | 输出 JSON 而不是表格 |
| `--out <file>` | | 同时把 JSON 写入文件 |

如何阅读结果：

- 分别统计计划（`planned`）、成功（`ok`）、失败（`failed`）、超时（`timeout`）和未执行（`not_run`）的次数。
  成功率为 `ok / planned`：失败、超时以及因 Ctrl+C 未执行的次数都计入分母。
- 中位数（`median`）和 p95（最近秩法）只用成功的尝试计算。全部失败时为 `null`。
- 失败按原因计数（`refused`、`closed`、`malformed`、`too_large`、`timeout` 等）。
- 响应过大、中途断开、格式错误或没有响应时，该次尝试以失败或超时结束，然后继续下一次。
- JSON 不包含房间、Node ID、主机名或 IP 地址、玩家名称和服务器描述。目标只记录 `loopback` / `remote` 和端口号，
  服务器信息 JSON 只用于检查格式和记录大小。
- 退出码：所有计划次数都成功为 `0`，否则为 `1`，参数错误为 `2`。

### 比较直接连接与经隧道连接

用相同设置（`--count`、`--interval-ms`、`--timeout-ms` 等）测两次并比较：

```sh
# 主机电脑：直接连接服务器
node scripts/minecraft-ping.mjs --label direct --count 50 --out direct.json
# 玩家电脑：经隧道的本地端口
node scripts/minecraft-ping.mjs --label tunnel --count 50 --out tunnel.json
# 把两个文件放到同一台电脑上比较
node scripts/minecraft-ping.mjs --compare direct.json tunnel.json
```

- 比较结果显示 `tunnel - direct` 的差值，设置不同时会发出警告。
- 每次尝试都会建立新的 TCP 连接，所以经隧道测量时 **主机必须先用 `--remember` 批准**。否则批准等待时间会混入结果，
  或者尝试会超时。
- 经隧道时，`connect_ms` 是连到玩家本机监听所需的时间。穿过隧道的往返体现在 `status_ms`（包含主机端建立连接的时间）
  和 `ping_ms` 中。
- 服务器日志会为每次尝试记录一次 status 请求。请适度设置次数和间隔。

### 断开后到再次响应的时间

```sh
node scripts/minecraft-ping.mjs --recover --label tunnel-restart --out recover.json
```

1. 在玩家电脑上运行上面的命令，等待连续出现 `ok`。
2. 切断路径（例如在主机上执行 `mistl tunnel stop`）。
3. 恢复路径（例如在主机上执行 `mistl tunnel start`）。
4. 切断后第一次出现 `ok` 时脚本结束并显示结果。

`recovery_ms` 是从第一次失败尝试开始到之后第一次成功尝试结束的时间；`gap_ms` 是从切断前最后一次成功到同一时刻的时间。
精度取决于间隔（`--interval-ms`）和单次尝试所需时间。超过 `--max-wait-ms`（默认 300000）后以 `not_recovered` 结束。

## 单元测试

不监听任何端口，检查 VarInt 与数据包的构建和解析、分段接收、非法长度以及统计（包括全部失败的情况）：

```sh
node --test scripts/minecraft-ping.test.mjs
```

## 手动检查与结果记录

这些检查需要真实服务器、多台电脑或监听端口，不包含在自动测试中。记录中不要写房间、Node ID、DID、IP 地址或玩家名称。

记录环境：日期、`mistl --version`、Minecraft 版本、双方的网络类型（家庭光纤、移动网络等）。

| # | 检查项 | 方法 | 结果（未执行 / OK / NG） | 备注 |
| --- | --- | --- | --- | --- |
| 1 | 服务器只在本机监听 | 主机上 `node scripts/minecraft-ping.mjs --count 3` 成功，且同一局域网的其他设备无法访问主机的 25565 端口 | 未执行 | |
| 2 | 显示在服务器列表中 | 玩家 `connect` 后，服务器出现在 Minecraft 服务器列表中（批准后） | 未执行 | |
| 3 | 能加入并游玩 | 保持 `online-mode=true` 加入，能移动和放置方块 | 未执行 | |
| 4 | 未经批准无法进入 | 主机 `deny` 后，玩家既不能显示列表也不能加入 | 未执行 | |
| 5 | `--remember` | `approve <id> --remember` 后，重新连接不再出现待批准项 | 未执行 | |
| 6 | `verified: false` 的对方 | 批准只对本次有效，不会留在信任列表中 | 未执行 | |
| 7 | 撤销 | `trust --revoke` 后，新连接再次进入待批准 | 未执行 | |
| 8 | 更改端口 | 用 `25566:25565` 和 `localhost:25566` 能加入 | 未执行 | |
| 9 | 重新连接 | `tunnel stop` → `tunnel start` 以及守护进程重启后能再次加入 | 未执行 | |
| 10 | 批准等待与 Minecraft 超时 | 延迟批准时，Minecraft 等待多少秒后放弃 | 未执行 | |
| 11 | 不同网络 | 不在同一局域网的两台电脑（例如一方用移动网络）能加入 | 未执行 | |
| 12 | 多名玩家 | 两人以上能同时加入 | 未执行 | |
| 13 | `prevent-proxy-connections=true` | 在使用此设置的服务器上能否加入 | 未执行 | |
| 14 | 延迟比较 | 用相同设置测量直接连接和经隧道连接 | 未执行 | 中位数 / p95 / 成功率 |
| 15 | 断开后恢复 | 用 `--recover` 测量 `recovery_ms` | 未执行 | 切断方式和数值 |

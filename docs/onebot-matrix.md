# Cymothoa OneBot v11 能力支持矩阵

状态分档定义：
- **已实机验证**：已通过离线/实机集成链路与自动化测试验证。
- **官方 N-API 支持**：已按宿主官方 N-API 接口形态完成实现与单元测试，待实机账号联调复核。
- **架构边界外不提供**：依赖私有发包、内存注入或网页抓取，明确返回 `retcode = 1501`。

## 1. 传输协议与适配器

| 能力 | 状态 | 说明 |
| :--- | :--- | :--- |
| HTTP API (`POST JSON`) | 已实机验证 | `POST /{action}` + Bearer / query 鉴权 |
| HTTP API (`POST x-www-form-urlencoded`) | 已实机验证 | 自动转换布尔与整型常见字段 |
| HTTP API (`GET query`) | 已实机验证 | 查询参数自动类型转换 |
| 正向 WebSocket (`/` `/ws` `/api` `/event`) | 已实机验证 | `/api` 与 `/event` 严格角色隔离 |
| 反向 WebSocket (`X-Self-ID` / `X-Client-Role`) | 已实机验证 | 支持 `Universal` / `API` / `Event` 与断线退避重连 |
| HTTP POST 上报 (`X-Signature` HMAC-SHA1) | 已实机验证 | 按适配器独立配置 `post_secret` |
| 多适配器热重载 (`[[onebot.adapters]]`) | 已实机验证 | 零重启宿主与 `engine`，原子写回 `config.toml` |
| 消息格式 (`array` / `string` CQ 码) | 已实机验证 | 双向 CQ 解析 + `auto_escape` 兼容 |

## 2. 消息段支持

| 消息段 | 收 | 发 | 状态 | 说明 |
| :--- | :---: | :---: | :--- | :--- |
| `text` | 是 | 是 | 已实机验证 | 原生文本段与 CQ 编解码 |
| `at` (`qq` / `all`) | 是 | 是 | 已实机验证 | 群成员 UIN 与全体成员 |
| `reply` | 是 | 是 | 已实机验证 | 自动映射 `onebot_id` 与原生 `msgSeq` |
| `image` (`summary` / `sub_type`) | 是 | 是 | 已实机验证 | 支持本地文件、`http(s)://`、`base64://` 与 `/media` 代理 |
| `face` | 是 | 是 | 已实机验证 | 系统表情 `id` 双向映射（含 CQ 码） |
| `mface` | 是 | 是 | 官方 N-API 支持 | 商城表情 `emoji_id` / `emoji_package_id` / `key` / `summary` |
| `record` | 是 | 是 | 已实机验证 | 内置 SILK 编解码（进程外运行），按 SILK 帧数计算时长；MP3 / WAV / OGG 等需 `ffmpeg` |
| `video` | 是 | 是 | 已实机验证 | 支持本地/URL 发送与 MP4 `mvhd` 时长探测；无 `ffmpeg` 时使用内置缩略图 |
| `file` | 是 | 是 | 已实机验证 | 收发均带 `file_id`（群文件即群文件系统 ID）与 `file_size` |
| `forward` / `node` | 是 | 是 | 官方 N-API 支持 | 收：入站时经 `getMultiMsg` 展开，`data.id` 为引擎生成的转发 ID，`data.content` 内联节点（嵌套最多 8 层、单卡最多 300 节点、15 秒预算，超出或宿主拒绝时该层只给 `id`）；发：<=100 节点自定义合并转发（含事务回滚），节点 `name` / `uin` 暂被忽略，统一以 Bot 身份显示 |
| `json` | 是 | 是 | 官方 N-API 支持 | 与合并转发卡片自动分流 |

## 3. 事件上报支持

| 事件 (`post_type` / `notice_type` / `request_type`) | 状态 | 说明 |
| :--- | :--- | :--- |
| `meta_event`: `lifecycle.connect` / `heartbeat` | 已实机验证 | 按适配器心跳周期独立触发 |
| `message`: `private` (`friend` / `group`) / `group` (`normal`) | 已实机验证 | 附带 `card`、`role`、`message_seq`、`temp_source` |
| `notice`: `group_recall` / `friend_recall` | 已实机验证 | 撤回事件同步更新本地状态 |
| `notice`: `group_increase` / `group_decrease` / `group_admin` / `group_ban` / `group_card` / `group_upload` | 官方 N-API 支持 | 经 `bridge.js` 群与文件监听转发 |
| `notice`: `essence` | 官方 N-API 支持 | `add` 来自精华灰条：两端 JSON 灰条 busiId 2401（从 `jsonStr` 链接取 `msgSeq` / `msgRandom`，经 `getMsgsBySeqAndCount` 回查原消息得到 `message_id` 与 `sender_id`；`operator_id` 取灰条中不是发送者的用户，灰条没有用户时查精华列表第一页，仍查不到时记为发送者）；手表另认 subtype 7 `essenceElement`，`isSetEssence = 0` 记为 `delete`（无操作者信息，`operator_id` 记为发送者）。宿主找不回原消息或发送者时不上报。`onGroupEssenceListChange` 只带群号，不产生事件，因此桌面不上报 `delete`。2401 灰条的 `jsonStr` 结构依开源实现推断，尚无实机样本 |
| `notice`: `friend_add` / `notify` (`poke` / `input_status`) / `group_msg_emoji_like` | 官方 N-API 支持 | 覆盖戳一戳、输入状态、表情回应 |
| `request`: `friend` / `group` (`add` / `invite`) | 官方 N-API 支持 | 生成 `flag` 供审批动作消费 |

## 4. 动作支持矩阵

### 4.1 基础消息与扩展消息

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `send_private_msg` / `send_group_msg` / `send_msg` | 已实机验证 | 兼容消息段数组、CQ 字符串与 `auto_escape` |
| `delete_msg` / `get_msg` | 已实机验证 | 基于 `redb` 持久映射与原生拉取 |
| `get_forward_msg` | 官方 N-API 支持 | `id` 接受转发段的 `id`（`<message_id>` 或嵌套的 `<message_id>_<节点 msgId>`）、所在消息的 `message_id` 与宿主 `resId`；已入站展开的卡片直接从库返回，否则实时拉取，宿主拒绝时返回 `retcode = 1500` 并带宿主错误信息。每个节点含 `time`、`user_id`、`sender{user_id,nickname}`、`message`（嵌套转发内联）、`content`（嵌套转发只给 `id`）、`raw_message`；节点内媒体带 `/media` URL，经 `downloadRichMedia` 按节点 msgId 取回 |
| `send_group_forward_msg` / `send_private_forward_msg` / `send_forward_msg` | 已实机验证 | 自定义节点上限 100 |
| `get_group_msg_history` / `get_friend_msg_history` | 已实机验证 | 缺省 `message_seq` 走 `getAioFirstViewLatestMsgs`，带锚点走 `getMsgsBySeqAndCount` 并回填 `onebot_id` |
| `mark_msg_as_read` / `mark_group_msg_as_read` / `mark_private_msg_as_read` | 已实机验证 | 调用 `setMsgRead` |
| `set_msg_emoji_like` / `fetch_emoji_like` | 已实机验证 | 表情回应设置与拉取 |
| `forward_friend_single_msg` / `forward_group_single_msg` | 已实机验证 | 单条消息转发（真实 `Map` 参数） |
| `send_poke` / `group_poke` / `friend_poke` | 已实机验证 | 调用 `sendNudge(peer, 目标 UIN, 群号或好友 UIN)` |
| `ocr_image` / `.ocr_image` | 已实机验证 | 经 `stage_single_file` 隔离校验后走 `rich_media.getScreenOCR` |
| `set_input_status` | 官方 N-API 支持 | 调用 `sendShowInputStatusReq` |

### 4.2 媒体与群文件系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_image` | 已实机验证 | 支持按真实 `file_name` / `md5` / `native_msg_id:element_id` 查询并返回 `/media` URL |
| `get_record` / `get_file` | 已实机验证 | 按 `file` / `file_id` 查询，返回本地缓存路径、鉴权 `/media` URL 与元数据；`get_record` 输出 SILK 以外格式需 `ffmpeg` |
| `upload_private_file` / `upload_group_file` | 已实机验证 | 按文件大小放宽发送确认等待，返回 `file_id`；`folder` / `folder_id` 指定群目录 |
| `get_group_file_system_info` / `get_group_root_files` / `get_group_files_by_folder` | 已实机验证 | 走 `getRichMediaService()` + `onGroupFileInfoUpdate`（实测拉取真实群文件列表与容量计数） |
| `get_group_file_url` | 已实机验证 | 按 `file_id` 返回 `/media` URL；仅限以消息形式出现过的文件，只在群文件列表中出现的文件返回 `1404` |
| `create_group_file_folder` / `delete_group_folder` / `rename_group_folder` | 官方 N-API 支持 | 群目录管理 |
| `delete_group_file` / `rename_group_file` | 已实机验证 | 兼容 NapCat 参数名（`current_parent_directory` 等） |
| `move_group_file` / `trans_group_file` | 官方 N-API 支持 | 群文件移动与转永久 |

### 4.3 群管理、群资料、精华与公告

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_group_list` | 已实机验证 | 身份缓存 + 实时刷新 |
| `get_group_member_list` / `get_group_member_info` | 官方 N-API 支持 | 成员含 go-cqhttp 全字段（`join_time` / `last_sent_time` / `level` / `title` / `title_expire_time` / `shut_up_timestamp`）；`no_cache` 透传宿主 `getAllMemberList` forceFetch；宿主返回非零 `errCode` 时报错；`get_group_member_info` 缓存未命中时强制刷新重试一次，并合并陌生人资料的 `sex` / `age` / `area`；成员记录本身无性别/年龄/地区 |
| `set_group_ban` / `set_group_kick` / `set_group_card` / `set_group_name` / `set_group_add_request` | 已实机验证 | 基础群管与加群审批 |
| `get_group_info` / `get_group_info_ex` | 已实机验证 | 合并 `getGroupDetailInfo` 与群列表摘要并规范化输出 |
| `set_group_whole_ban` / `set_group_admin` / `set_group_leave` / `set_group_remark` | 官方 N-API 支持 | 扩展群权限与备注管理 |
| `get_group_at_all_remain` / `get_group_shut_list` / `get_group_system_msg` | 已实机验证 | 全员余量、禁言列表与单屏系统通知 |
| `get_essence_msg_list` | 官方 N-API 支持 | 两端都走 `group.fetchGroupEssenceList(req, pskey)`，pskey 经 `helper.getPskey` 换取；每页 50 条，按页取到 `isEnd` 或没有新条目为止（最多 20 页）；输出 NapCat 字段（`msg_seq`、`msg_random`、`sender_*`、`operator_*`、`content`，`content` 只含文本、表情、图片三类）；宿主能经 `getMsgsBySeqAndCount` 找回原消息时 `message_id` 为本地 id（原消息顺带入库），找不到或回查总耗时超过 20 秒时为 0。桌面回包结构与 `pageStart` 语义按开源实现推断 |
| `set_essence_msg` / `delete_essence_msg` | 官方 N-API 支持 | 先经 `msg.getMsgsByMsgId` 取原消息的 `msgSeq` / `msgRandom`，再调 `group.addGroupEssence` / `removeGroupEssence`；宿主找不到原消息时返回 `retcode = 1404`，宿主拒绝时返回其 `wording` |
| `_get_group_notice` | 已实机验证 | 自动换取群服务 `p_skey` 并等待 `onGetGroupBulletinListResult` |
| `_send_group_notice` / `_del_group_notice` | 官方 N-API 支持 | 群公告发布（配图经 `stage_single_file` 校验）与删除 |

### 4.4 账号、好友与系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_login_info` / `get_status` / `get_version_info` / `can_send_image` / `can_send_record` | 已实机验证 | 基础元信息 |
| `get_friend_list` / `get_friends_with_category` | 已实机验证 | 好友列表与分组规范化输出 |
| `get_stranger_info` | 官方 N-API 支持 | 陌生人无 uid 时按 uin 走 `getUserDetailInfoByUin`；`level` 按 crown*64+sun*16+moon*4+star 计算；附 `remark` / `long_nick` / `reg_time` / `area`；宿主无年龄时按出生年估算（忽略月日）；`login_days` 无宿主来源，固定为 0 |
| `set_friend_add_request` / `send_like` / `delete_friend` / `set_friend_remark` | 官方 N-API 支持 | 好友申请审批、点赞与维护；`set_friend_add_request` 的 `remark` 在同意后调 `setBuddyRemark` 生效，备注失败时报错并注明申请已同意 |
| `get_cookies` / `get_csrf_token` / `get_credentials` / `get_online_clients` / `set_restart` | 已实机验证 | `tip_off.getPskey` + DJB `bkn`、`msg.getOnLineDev` 与 `engine` 优雅重启（宿主 PID 不变） |
| `clean_cache` / `set_qq_profile` / `set_qq_avatar` | 官方 N-API 支持 | 媒体缓存清理、资料修改与受限头像上传 |

### 4.5 架构边界外动作（显式拒绝 `retcode = 1501`）

| 动作 | 状态 | 原因 |
| :--- | :--- | :--- |
| `send_packet` | 架构边界外不提供 | 原始底层发包超出官方 N-API 边界 |
| `nc_get_packet_status` | 架构边界外不提供 | 私有发包通道状态查询 |
| `get_rkey` | 架构边界外不提供 | 依赖非官方协议签名通道 |
| `get_group_honor_info` | 架构边界外不提供 | 两端宿主内核都没有群荣誉榜接口；`getGroupHonorList` 只返回本账号在各群佩戴的荣誉 id，榜单只能抓 qun.qq.com 网页 |

### 4.6 手表版（`host.kind = "watch"`）额外拒绝的动作（`retcode = 1501`）

手表宿主没有下列能力，要实现只能自行拼装 OIDB 原始包，超出 4.5 的架构边界。桥直接回 `unsupported`，错误信息写明原因。表中未列出的动作与桌面版一致。

| 动作 | 原因 |
| :--- | :--- |
| `send_like` | 内核没有点赞服务，只能发 OIDB 0x7e5 原始包 |
| `send_poke` / `group_poke` / `friend_poke` | 内核没有戳一戳接口，只能发 OIDB 0xed3 原始包 |
| 带 `company` 或 `college` 的 `set_qq_profile` | 宿主没有这两个字段的写接口，整个调用返回 1501，不做任何修改 |

手表版走宿主原生接口、与桌面版实现方式不同的动作：

| 动作 | 手表版实现 |
| :--- | :--- |
| `get_cookies` / `get_csrf_token` / `get_credentials` | `ITicketRuntimeService.getPskey` 换取 pskey，过期时等待宿主刷新，刷新失败时返回宿主给出的错误 |
| `_get_group_notice` / `_send_group_notice` / `_del_group_notice` | 内核群公告接口带 pskey 调用，配图先中转到宿主再上传 |
| `ocr_image` | `rich_media.getScreenOCR`，图片先中转到宿主 |
| `set_qq_profile` | 昵称 `setNickName`，签名 `setLongNick`，邮箱改写宿主资料记录后 `modifySelfProfile` |
| 快捷登录（WebUI） | 列出手表应用保存过的账号，未登录时按应用自己的「以该账号登录」路径恢复仍有效的会话；已登录其他账号时先登出再切换 |

以上手表版路径尚待真实账号验证。

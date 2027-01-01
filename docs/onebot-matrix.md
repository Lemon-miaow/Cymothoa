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
| HTTP POST 上报 (`X-Signature` HMAC-SHA1) | 已实机验证 | 按适配器独立配置 `post_secret`；不跟随重定向，3xx 回包视为没有快速操作 |
| HTTP POST 快速操作 | 官方 N-API 支持 | 上报得到 2xx 且回包是不超过 64 KiB 的非空 JSON 对象时，按 `.handle_quick_operation` 同样的规则处理该事件；执行失败记入适配器错误状态 |
| 多适配器热重载 (`[[onebot.adapters]]`) | 已实机验证 | 零重启宿主与 `engine`，原子写回 `config.toml` |
| 消息格式 (`array` / `string` CQ 码) | 已实机验证 | 双向 CQ 解析 + `auto_escape` 兼容；`get_msg`、历史消息与最近会话里的 `message` 同样按适配器格式返回；`get_forward_msg` 与控制台调试器固定返回数组格式 |
| 媒体链接（`url` 字段） | 官方 N-API 支持 | 启用 HTTP 服务适配器后，媒体段与 `get_image` 等动作带 `/media` URL，直接 GET 即可下载，不需要访问令牌；链接末尾的 `sig` 是只对该媒体有效的签名，不含访问令牌，来源限制 `allowed_ips` 照常生效。协议端重启后旧链接失效，重新调用 `get_msg` 或 `get_image` 取得新链接 |
| 未知 CQ 码与未知消息段 | 官方 N-API 支持 | 字符串格式里未知类型的 CQ 码返回 `retcode = 1400`（`unsupported segment type: <类型>`），已知类型参数非法（如 `at` 的 `qq` 不是数字）返回 1400 `malformed <类型> segment`，与数组格式的未知段、非法段一致；go-cqhttp / NapCat 遇未知元素跳过并告警。不闭合、类型为空或参数缺 `=` 的片段仍按字面文本发送 |
| 请求大小与动作顺序 | 官方 N-API 支持 | HTTP 请求体、正向与反向 WebSocket 的单条消息上限均为 72 MiB，更大的文件用 `upload_file_stream` 分块上传；返回内容超过同一上限时该动作返回 1429；同一条 WebSocket 连接上的动作按到达顺序逐个执行，排队满 64 个或合计达到 72 MiB 时暂停读取 |

## 2. 消息段支持

| 消息段 | 收 | 发 | 状态 | 说明 |
| :--- | :---: | :---: | :--- | :--- |
| `text` | 是 | 是 | 已实机验证 | 原生文本段与 CQ 编解码 |
| `at` (`qq` / `all`) | 是 | 是 | 已实机验证 | 群成员 UIN 与全体成员；入站一条消息里的所有 @ 合并成一次 uid→UIN 查询 |
| `reply` | 是 | 是 | 官方 N-API 支持 | 自动映射 `onebot_id` 与原生 `msgSeq`（基础映射已实测）；入站 `replayMsgId` 为 0 时改用 `sourceMsgIdInRecords`，库里查不到原消息且带 `replayMsgSeq` 时，群聊经 `msg.getSingleMsg` 按 seq 回查（回包 `msgSeq` 必须一致，命中的原消息顺带入库，不上报事件），每条入站消息最多回查一次，私聊不做 seq 回查；回退路径尚未实机验证 |
| `image` (`summary` / `sub_type`) | 是 | 是 | 已实机验证 | 支持本地文件（须在 `media.upload_dir` 内）、`http(s)://`、`base64://`、分块上传得到的 `stream://`，以及已入库消息的媒体段里 `file` 的原值（不需要 `upload_dir`，引擎取回原文件后重新发送，尚未实机验证），其他媒体段与文件类动作的来源规则相同；入站 `file` 只在文件名为宿主 `<md5>.<扩展名>` 时保留原名，其余图片、语音、视频、文件一律为 `<native_msg_id>:<element_id>`（数组格式与 `raw_message` 一致），文件原名放 `name` |
| `face` | 是 | 是 | 已实机验证 | 系统表情 `id` 双向映射（含 CQ 码） |
| `mface` | 是 | 是 | 官方 N-API 支持 | 商城表情 `emoji_id` / `emoji_package_id` / `key` / `summary` |
| `record` | 是 | 是 | 已实机验证 | 内置 SILK 编解码（进程外运行），按 SILK 帧数计算时长；发送 SILK / AMR 时原样发出，不限时长；MP3 / WAV / OGG 等需 `ffmpeg`，只转码前 600 秒；收到的语音经 `get_record` 转换格式时，超过 600 秒的 SILK 拒绝解码，其余格式只转换前 600 秒 |
| `video` | 是 | 是 | 已实机验证 | 支持本地/URL 发送与 MP4 `mvhd` 时长探测；无 `ffmpeg` 时使用内置缩略图 |
| `file` | 是 | 是 | 已实机验证 | 收发均带 `file_id`（群文件即群文件系统 ID）与 `file_size` |
| `forward` / `node` | 是 | 是 | 官方 N-API 支持 | 收：入站时经 `getMultiMsg` 展开，`data.id` 为引擎生成的转发 ID，`data.content` 内联节点（嵌套最多 8 层；同一条消息的所有卡片共用 300 节点、15 秒与 1 MiB 预算，同时最多展开 2 条消息，库里已内联过的 `resId` 不再展开；超出、闸门已满或宿主拒绝时该卡只给 `id`，可再经 `get_forward_msg` 实时拉取）；发：`message` 全由 `node` 段组成时，`send_msg` 等发送动作按合并转发发出；节点 `content` 全由 `node` 组成时成为嵌套卡片，外层卡片内最多再嵌 3 层，含嵌套节点在内合计不超过 100 个；`id` 节点可引用任意会话中已入库的消息，同一层节点全部来自同一会话时直接转发，否则先把内容（含媒体）发到本账号自己的会话，转发后撤回；节点 `name` / `uin` 暂被忽略，统一以 Bot 身份显示。嵌套发送与跨会话引用尚未实机验证 |
| `json` | 是 | 是 | 官方 N-API 支持 | 与合并转发卡片自动分流 |
| `dice` / `rps` | 是 | 是 | 官方 N-API 支持 | 骰子与猜拳。发：以动态表情发出，无参数，点数与手势由宿主决定；收：`data.result` 为宿主给出的结果，宿主没给结果时按普通 `face` 上报；尚未实机验证 |
| `contact` | 否 | 是 | 官方 N-API 支持 | 推荐好友或群名片：`type` 为 `qq`（缺省）或 `group`，`id` 为 QQ 号或群号，非法时返回 1400；名片内容由 `buddy.getBuddyRecommendContactArkJson` / `group.getGroupRecommendContactArkJson` 生成；尚未实机验证 |

## 3. 事件上报支持

| 事件 (`post_type` / `notice_type` / `request_type`) | 状态 | 说明 |
| :--- | :--- | :--- |
| `meta_event`: `lifecycle.connect` / `heartbeat` | 已实机验证 | 按适配器心跳周期独立触发；`status.online` 与 `get_status` 的 `online` 一致，账号掉线后为 `false`（判定规则见 `bot_offline`） |
| `message`: `private` (`friend` / `group`) / `group` (`normal`) | 已实机验证 | 附带 `card`、`role`、`message_seq`、`temp_source`；`sender.nickname` 为 QQ 昵称、`sender.card` 为群名片；群消息附带宿主 `peerName` 给出的 `group_name`（NapCat 扩展字段，宿主未给时省略）；群消息发送者 uid 未缓存时按群拉取一次成员列表并写入整批 uid↔uin（每群 60 秒冷却），仍解析不出的计入状态页 `dropped_unresolved`（成员列表兜底尚未实机验证）；账号上线前发出的消息（首次登录前、掉线期间）以及宿主推送时已发出超过 10 分钟的消息只入库，不上报，同时推送的群提示与群文件通知也不上报，可用 `get_group_msg_history` / `get_friend_msg_history` 查询；判定以本机时钟为准（尚未实机验证） |
| `notice`: `group_recall` / `friend_recall` | 已实机验证 | 撤回事件同步更新本地状态；同一条消息只在首次标记撤回时上报一次，手表无 `operatorUid` 的兜底撤回推迟 1.5 秒让带操作者的灰条先上报；撤回推送早于原消息入库时先保留，待消息事件上报后再上报（去重、延迟与提前到达的撤回尚未实机复验） |
| `notice`: `group_increase` / `group_admin` / `group_upload` | 官方 N-API 支持 | 经 `bridge.js` 群与文件监听转发；`group_increase` 的 `sub_type` 按灰条 `memberAdd.showType` 判定：2–7（扫码、邀请）记 `invite` 并取邀请人为 `operator_id`（3、7 的邀请人与 4、6 在灰条缺少成员 uid 时的入群者为本账号），其余记 `approve`，8（已是成员）不上报；`showType` 序号与各分支字段路径来自宿主枚举定义，尚无实机样本 |
| `notice`: `group_ban` | 官方 N-API 支持 | 来自禁言灰条；全员禁言上报 `user_id` 0、`duration` -1，解除记 `lift_ban`、`duration` 0；灰条成员与操作者 uid 未缓存时按群拉取成员列表补全 |
| `notice`: `group_card` | 官方 N-API 支持 | 来源为 `onMemberInfoChange` 成员快照与收到的群消息 `sendMemberName`，与本地记录的上一次名片比较，仅在真实变化时上报；某成员首次被观察到时只记录不上报，旧时间戳的快照不覆盖新记录 |
| `notice`: `group_decrease` | 官方 N-API 支持 | 来自群系统通知（踢出、被踢、退群）；宿主只向管理员和被踢账号推送这类通知，普通成员身份下看不到他人退群或被踢 |
| `notice`: `essence` | 官方 N-API 支持 | `add` 来自精华灰条：两端 JSON 灰条 busiId 2401（从 `jsonStr` 链接取 `msgSeq` / `msgRandom`，经 `getMsgsBySeqAndCount` 回查原消息得到 `message_id` 与 `sender_id`；`operator_id` 取灰条中不是发送者的用户，灰条没有用户时查精华列表第一页，仍查不到时记为发送者）；手表另认 subtype 7 `essenceElement`，`isSetEssence` 为 0 或 `false` 记为 `delete`、非零或 `true` 记为 `add`（无操作者信息，`operator_id` 记为发送者），字段缺失或无法识别时不上报。宿主找不回原消息或发送者时不上报。`onGroupEssenceListChange` 只带群号，不产生事件，因此桌面不上报 `delete`。2401 灰条的 `jsonStr` 结构依开源实现推断，尚无实机样本 |
| `notice`: `friend_add` / `notify` (`poke`) | 官方 N-API 支持 | 覆盖好友添加与戳一戳 |
| `notice`: `notify` (`input_status`) | 官方 N-API 支持 | 两端监听 `onInputStatusPush`；`fromUin` 兼容数字 uin 与 `u_` uid，`event_type` 与 `status_text` 原样透传，私聊时 `group_id` 为 0（同 NapCat）；推送字段形态与自身输入是否回显尚无实机样本 |
| `notice`: `bot_offline` | 官方 N-API 支持 | 本账号掉线时上报一次，带 `user_id`、`tag`、`message`。`tag` 取值：`kicked` 被踢（手表版含退出登录），立即上报；`link_lost` 与服务器的连接断开、`status_offline` 宿主报告账号离线、`session_gone` 登录会话失效、`host_gone` 宿主进程断开，这四种持续 60 秒没有恢复才上报。只监听宿主已有的回调，不主动查询。收到消息或发送成功即视为恢复；掉线期间每 30 秒放行一次发送用于确认，其余发送返回错误。手表版的 `status_offline` 只有在线标志一个来源，桌面版另有账号自身状态。桌面宿主登录过程中也会回调 `onLogoutSucceed`，因此不以它判断退出；在桌面宿主里手动退出账号没有单独的信号。连接断开与恢复的信号已在两种宿主上断网实测，测试时均未登录（手表客户端登录后才分发这些回调，测试中由测试代码代为启动）；已登录的桌面账号断网约 54 秒后宿主会报告离线（已实测），从判定到上报的完整流程尚未用已登录账号验证 |
| `notice`: `group_msg_emoji_like` | 官方 N-API 支持 | 仅覆盖他人对本账号消息的回应：解析 templId 10382 灰条，`<qq jp>` 为操作者、`<url msgseq>` 在本地该群最近 500 条消息内按 seq 回查 `message_id`、`<face id>` 为表情；回查不到原消息时不上报。他人消息上的回应宿主不推送灰条，无法上报。10382 XML 结构依开源实现推断，尚无实机样本 |
| `request`: `friend` / `group` (`add` / `invite`) | 官方 N-API 支持 | 生成 `flag` 供审批动作消费；`invite` 表示本账号被邀请入群，`user_id` 为邀请人；直接申请与成员邀请他人后待管理员审批的请求都记 `add`，`user_id` 为入群者；群请求 `flag` 为 `seq\|通知类型\|群号`，来自宿主可疑请求列表（`doubt`）时追加 `\|1`。桌面另监听 `onGroupNotifiesUpdatedV2`，`onGroupSingleScreenNotifiesV2` 取 seq 之后的第一个数组作为通知列表（参数顺序按手表内核签名推断） |

## 4. 动作支持矩阵

### 4.1 基础消息与扩展消息

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `send_private_msg` / `send_group_msg` / `send_msg` | 已实机验证 | 兼容消息段数组、CQ 字符串与 `auto_escape`；全由 `node` 段组成的消息按合并转发发出并返回 `message_id`；私聊对象不是好友、且能确定来源群时按临时会话发送，来源群取参数 `group_id`，缺省查 `msg.getTempChatInfo`，发送前先调 `msg.prepareTempChat`，其余情况按普通私聊发送；临时会话尚未实机验证 |
| `delete_msg` / `get_msg` | 已实机验证 | 基于 `redb` 持久映射与原生拉取；配置 `[storage] retain_days` 后，超过天数的消息连同索引与媒体缓存每小时清理一次，之后按其 `message_id` 查询返回未找到（默认不清理）；`get_msg` 附 `emoji_likes_list`（每种表情的回应数），向宿主实时读取，宿主没有应答时省略该字段；读取回应尚未实机验证 |
| `get_forward_msg` | 官方 N-API 支持 | `id` 接受转发段的 `id`（`<message_id>` 或嵌套的 `<message_id>_<节点 msgId>`）、所在消息的 `message_id` 与宿主 `resId`；已入站展开的卡片直接从库返回，否则实时拉取，宿主拒绝时返回 `retcode = 1500` 并带宿主错误信息。每个节点含 `time`、`user_id`、`sender{user_id,nickname}`、`message`（嵌套转发内联）、`content`（嵌套转发只给 `id`）、`raw_message`；节点内媒体带 `/media` URL，经 `downloadRichMedia` 按节点 msgId 取回；读取收到的合并转发已在桌面版实测 |
| `send_group_forward_msg` / `send_private_forward_msg` / `send_forward_msg` | 已实机验证 | 节点上限 100（含嵌套节点），嵌套与引用规则见 `node` 段；私聊可带 `group_id` 发往临时会话（尚未实机验证） |
| `get_group_msg_history` / `get_friend_msg_history` | 官方 N-API 支持 | 缺省 `message_seq` 走 `getAioFirstViewLatestMsgs`，带锚点走 `getMsgsBySeqAndCount` 并回填 `onebot_id`（基础拉取已实测）；历史消息里的 `at` 与 `reply` 同入站一样解析出 QQ 号与 `message_id`，同批消息按 `msgSeq` 升序入库，批内被引用的消息先入库，返回顺序不变；引用解析尚未实机验证 |
| `mark_msg_as_read` / `mark_group_msg_as_read` / `mark_private_msg_as_read` | 已实机验证 | 调用 `setMsgRead`；可给 `message_id`，标记该消息所在的会话，查不到该消息时改用同时给出的 `user_id` / `group_id` |
| `set_msg_emoji_like` / `fetch_emoji_like` | 官方 N-API 支持 | 表情回应设置与拉取（系统表情回应已实测）；`emoji_id` 超过 3 位按 Unicode 表情传 `emojiType` 2，其余传 1，`fetch_emoji_like` 可用 `emojiType` 覆盖，`count` 缺省 20，翻页时把上次返回的 `cookie` 传回；兼容 NapCat 参数名 `emojiId`；原消息没有 `msgSeq` 时返回 `retcode = 1404`。用 `emojiType` 2 设置 Unicode 表情回应已在桌面版实测 |
| `forward_friend_single_msg` / `forward_group_single_msg` | 已实机验证 | 单条消息转发（真实 `Map` 参数） |
| `send_poke` / `group_poke` / `friend_poke` | 已实机验证 | 调用 `sendNudge(peer, 目标 UIN, 群号或好友 UIN)`；私聊以 `user_id` 指定会话，`target_id` 指定被戳的人，缺省为 `user_id`；私聊里戳另一方以外的人尚未实机验证 |
| `ocr_image` / `.ocr_image` | 官方 N-API 支持 | 经 `stage_single_file` 隔离校验后走 `rich_media.getScreenOCR`；桌面在回包没有识别结果时等待 `onQQScreenOCRComplete`，10 秒内没有推送返回 `retcode = 1500`，宿主非零 `result` 同样返回 1500；推送等待与超时报错尚未实机验证 |
| `set_input_status` | 官方 N-API 支持 | 调用 `sendShowInputStatusReq` |
| `_mark_all_as_read` | 官方 N-API 支持 | 调用 `msg.setAllC2CAndGroupMsgRead` |
| `get_emoji_likes` | 官方 N-API 支持 | `getMsgEmojiLikesList` 每页 15 条，按 `cookie` 翻页到 `isLastPage`；`count` 为 0 时取到最后一页，否则取够 `count` 条即停；翻页超过 25 秒返回 `retcode = 1429`；输出 `emoji_like_list[{user_id, nick_name}]`（`user_id` 为宿主 `tinyId`，同 NapCat）；`emoji_type` 缺省规则同 `set_msg_emoji_like` |
| `fetch_ptt_text` | 官方 N-API 支持 | 取原消息的语音元素调 `msg.translatePtt2Text`，再回查消息读 `pttElement.text`；消息不含语音返回 1400，宿主没给出文字返回 1500 |
| `click_inline_keyboard_button` | 官方 N-API 支持 | 调用 `msg.clickInlineKeyboardButton`，参数同 NapCat（`msg_seq` 缺省 `10086`），仅群聊 |
| `get_recent_contact` | 官方 N-API 支持 | `recent_contact.getRecentContactListSnapShot(count)`（缺省 10），逐条经 `getMsgsByMsgId` 取最后一条消息入库，放在 `lastestMsg`（沿用 NapCat 拼写）；单聊、群聊以外的会话、取不到消息或整个请求已超过 25 秒时为 null |
| `fetch_custom_face` / `fetch_custom_face_detail` | 官方 N-API 支持 | `msg.fetchFavEmojiList`（`count` 缺省 48）；前者只返回 URL 列表，后者返回宿主原始条目 |
| `add_custom_face` | 官方 N-API 支持 | `file` 经 `stage_single_file` 校验并中转到宿主后调 `msg.addFavEmoji`，`md5` 与文件大小由桥计算，`file_name` 缺省取文件名 |
| `delete_custom_face` / `set_custom_face_desc` | 官方 N-API 支持 | `msg.deleteFavEmoji`（合并 `ids`、`res_id`、`id` 三个参数，为空返回 1400）与 `msg.modifyFavEmojiDesc` |
| `.handle_quick_operation` | 官方 N-API 支持 | `context` 为事件、`operation` 为操作，换成普通动作依次执行，遇到第一个失败即返回其结果。消息事件：`reply` 经 `send_msg` 回复，群聊引用原消息，`at_sender` 为真时再 @ 发送者（同 NapCat），`auto_escape` 透传；群聊另支持 `delete`、`kick`、`ban`（`ban_duration` 缺省 30 分钟，`kick` 优先）。请求事件：给出 `approve` 时调 `set_friend_add_request`（带 `remark`）或 `set_group_add_request`（带 `reason`）。其余事件不做处理 |

### 4.2 媒体与群文件系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_image` | 已实机验证 | 支持按消息段 `file`（`<md5>.<扩展名>` 或 `native_msg_id:element_id`）/ `md5` 查询并返回 `/media` URL；发送者自定的文件名不作查询键 |
| `get_file` | 已实机验证 | 按消息段 `file` / `file_id` / `md5` 查询，返回本地缓存路径、`/media` URL 与元数据；群文件列表给出的 `file_id` 同样可用，见 `get_group_file_url` |
| `get_record` | 官方 N-API 支持 | 同 `get_file`（基础查询已实测）；`out_format` 可为 `mp3`、`wav`、`ogg`、`flac`、`m4a`、`wma`、`spx`、`amr`（需 `ffmpeg`），`silk` 返回原文件，其他值返回 1400；转换结果会复用，`file`、`file_size`、`file_name`（换扩展名）指向转换后的文件，另附其 `base64`，`url` 带参数 `format=<格式>`；转码路径尚未实机验证 |
| `upload_private_file` / `upload_group_file` | 已实机验证 | 按文件大小放宽发送确认等待，返回 `file_id`；`folder` / `folder_id` 指定群目录；`upload_private_file` 可带 `group_id` 发往临时会话（尚未实机验证） |
| `upload_file_stream` | 官方 N-API 支持 | 分块上传：同一 `stream_id` 逐次发送 `chunk_data`（base64）与 `chunk_index`（从 0 起），首个请求必须带 `total_chunks`，可带 `file_size`、`expected_sha256`、`filename`；块发齐后单独发一次 `is_complete` 结束上传，返回 `file_path`（`stream://` 地址，可用在任何接受本地文件的参数里）、`file_size` 与 `sha256`；`verify_only` 查询进度，`reset` 丢弃上传。大小或哈希不符时返回 1400 并丢弃，缺块时返回 1400 并保留已收的块；同时最多 8 个未完成的上传、每个最多 10000 块，文件不超过 `media.max_file_bytes`，超出返回 1429；10 分钟没有新块即丢弃，未知 `stream_id` 返回 1404。完成的文件按 `file_retention`（毫秒，缺省 5 分钟，0 或超过 1 小时按 1 小时）保留 |
| `clean_stream_temp_file` | 官方 N-API 支持 | 丢弃全部未完成与已完成的分块上传 |
| `download_file_stream` / `download_file_image_stream` / `download_file_record_stream` | 官方 N-API 支持 | 按 `file` 或 `file_id` 分帧返回文件：先是 `file_info`，再是若干 `file_chunk`（`index`、`data` 为 base64、`size`、`progress`），最后是 `file_complete`；`chunk_size` 缺省 64 KiB，限制在 1 KiB 至 1 MiB；`download_file_record_stream` 接受 `out_format`，取值同 `get_record`；失败时返回一帧 `type` 为 `error` 的结果。每帧带 `echo` 与 `stream: "stream-action"`，HTTP 以 `\r\n\r\n` 分隔各帧，WebSocket 每帧一条消息 |
| `get_group_file_system_info` | 官方 N-API 支持 | 走 `getRichMediaService()` 容量与文件计数（基础查询已实测）；两端宿主都没有文件数上限字段，`limit_count` 省略不填；桌面 `batchGetGroupFileCount` 失败时返回错误，不再记为 0 |
| `get_group_root_files` / `get_group_files_by_folder` | 官方 N-API 支持 | 走 `getGroupFileList` + `onGroupFileInfoUpdate`（拉取真实群文件列表已实测）；桌面 8 秒内没有推送时返回 `retcode = 1500`，空目录时宿主是否推送尚未实机确认；每页 50 条，按 `nextIndex` 翻页到 `isEnd`，最多 40 页、总耗时 35 秒，超出返回错误；`file_count` 限制返回条数，`folder` 为 `folder_id` 的别名；宿主没给 `busid` 时为 null；宿主非零 `retCode` 返回错误。翻页尚未实机验证 |
| `get_group_file_url` / `get_private_file_url` | 已实机验证 | 按 `file_id` 返回 `/media` URL（以消息形式出现过的文件已实测）；没有以消息形式出现过、只在群文件列表里出现过的文件，由宿主按列表记录下载（`rich_media.downloadFileForModelId`，最长约 2 分钟），列表记录只存在引擎内存里，重启后需重新拉取列表；两处都没见过的 `file_id` 返回 1404；按列表下载尚未实机验证 |
| `create_group_file_folder` / `delete_group_folder` / `rename_group_folder` | 官方 N-API 支持 | 群目录管理 |
| `delete_group_file` / `rename_group_file` | 已实机验证 | 兼容 NapCat 参数名（`current_parent_directory` 等）；删除时可带 `busid` 或 `bus_id`（两者同时给出且不同时返回 1400），缺省与重命名时都向宿主 `getGroupFileInfo` 查询，查不到返回 1404；向宿主查询 `busid` 尚未实机验证 |
| `move_group_file` / `trans_group_file` | 官方 N-API 支持 | 群文件移动与转永久；移动时的 `busid` 获取方式同 `rename_group_file` |
| `create_flash_task` | 官方 N-API 支持 | `files` 为一个或多个文件，桌面版还可以是 `media.upload_dir` 内的目录（校验规则同 `send_online_folder`），逐个校验并按原名中转后调 `flash.createFlashTransferUploadTask`；封面取 `thumb_path`，缺省时单张图片用自身、单个视频用第一帧（需 `ffmpeg`），其余情况没有封面；一次最多 1000 个文件，合计不超过 `media.max_file_bytes` 的 10 倍，超出返回 1429；`validitySeconds` 只接受 1209600、7776000、15552000，缺省 14 天；宿主上传在调用返回后进行，中转副本保留 1 小时，保留中的副本合计超过 `media.max_file_bytes` 的 40 倍时拒绝新的闪传、在线文件与分块上传；目录与自动封面尚未实机验证 |
| `get_flash_file_list` / `get_fileset_info` / `get_share_link` / `get_fileset_id` / `download_fileset` | 官方 N-API 支持 | 依次调 `flash.getFileList`（只返回顶层前 18 条，`rsp.result` 非零时返回 1500）、`getFileSet`、`getShareLinkReq`、`getFileSetIdByCode`（`share_code` 可传整条分享链接，取第一个 `=` 之后的部分）、`startFileSetDownload` |
| `get_flash_file_url` | 官方 N-API 支持 | 按 `file_name` 或 `file_index`（单个目录内从 0 起）在文件列表里逐页查找（最多 100 页），找到后调 `flash.startFileTransferUrl`，返回 `{transferUrl}`；整个列表里都没有返回 1404，超过 100 页返回 1429，宿主没给完整列表或没给链接返回 1500；翻页尚未实机验证 |
| `send_flash_msg` | 官方 N-API 支持 | `flash.sendFlashTransferMsg`；群发 `destType` 2，私聊先查 `buddy.isBuddy`，好友为 1，非好友按临时会话 100 |
| `get_online_file_msg` / `cancel_online_file` / `receive_online_file` / `refuse_online_file` | 官方 N-API 支持 | 仅私聊；依次调 `msg.getOnlineFileMsgs`、`cancelSendMsg`、`getRichMediaElement`、`refuseGetRichMediaElement`，`msg_id` / `element_id` 取自在线文件消息列表 |
| `send_online_file` | 官方 N-API 支持 | 仅私聊；文件经 `stage_single_file` 校验并中转，宿主发送调用不返回结果，桥在 10 秒内轮询在线文件列表找到新消息后返回 `{msgId, elementId}`，找不到返回 1500；`file_name` 缺省取原文件名；中转副本保留 1 小时 |
| `send_online_folder` | 官方 N-API 支持 | 仅私聊、仅桌面版；`folder_path` 须是 `media.upload_dir` 内的目录，引擎把整个目录复制到私有缓存目录，宿主只读副本；每个文件按单文件上传的规则校验（解析后须在 `upload_dir` 内、普通文件、无硬链接），目录里有符号链接或特殊文件时整个调用返回 1400；单个文件不超过 `media.max_file_bytes`、合计不超过其 10 倍、条目最多 1000 个，超出返回 1429；子目录最多 16 层，超出返回 1400；`folder_name` 缺省取原目录名；发送结果的获取方式同 `send_online_file`，副本保留 1 小时；尚未实机验证 |

### 4.3 群管理、群资料、精华与公告

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_group_list` | 已实机验证 | 身份缓存 + 实时刷新；附 `group_remark` 与 `group_all_shut`（全员禁言中为 -1，否则为 0）；`no_cache` 为真时让宿主向服务端重新拉取（尚未实机验证）；宿主登录后从未推送过群列表且等待超时时报错 |
| `get_group_member_list` / `get_group_member_info` | 官方 N-API 支持 | 成员含 go-cqhttp 全字段（`join_time` / `last_sent_time` / `level` / `title` / `title_expire_time` / `shut_up_timestamp`）；`no_cache` 透传宿主 `getAllMemberList` forceFetch，每群 60 秒内最多强刷一次，冷却期内返回宿主缓存；宿主返回非零 `errCode` 时报错；`get_group_member_info` 缓存未命中时强制刷新重试一次（同样受上述冷却限制），并合并陌生人资料的 `sex` / `age` / `area`；成员记录本身无性别/年龄/地区 |
| `set_group_ban` / `set_group_kick` / `set_group_card` / `set_group_name` | 已实机验证 | 基础群管；`set_group_ban` 的 `duration` 缺省 30 分钟，0 为解除；`set_group_name` 不接受空群名，宿主返回 1287 时改用普通成员方式重试一次（重试尚未实机验证） |
| `set_group_add_request` | 官方 N-API 支持 | 两端调 `group.operateSysNotify(doubt, {operateType, targetMsg: {seq, type, groupCode, postscript}})`，`doubt` 取自 `flag` 末尾的 `\|1`，拒绝理由放 `postscript`（桌面为空时填一个空格）；缺通知类型与群号的旧 `flag` 直接报错 |
| `get_group_info` | 已实机验证 | 合并 `getGroupDetailInfo` 与群列表摘要并规范化输出；宿主给出时附 `group_remark` 与 `group_all_shut`（全员禁言中为 -1，否则为 0）；两者都取不到时返回 `retcode = 1404` |
| `get_group_info_ex` | 官方 N-API 支持 | 在 `get_group_info` 的结果上叠加 `group.getGroupExt0xEF0Info` 返回的扩展资料；宿主没给扩展资料时返回 `retcode = 1500`；尚未实机验证 |
| `set_group_whole_ban` / `set_group_admin` / `set_group_leave` / `set_group_remark` | 官方 N-API 支持 | 扩展群权限与备注管理 |
| `get_group_at_all_remain` / `get_group_shut_list` | 已实机验证 | 全员余量与禁言列表 |
| `get_group_system_msg` | 官方 N-API 支持 | `getSingleScreenNotifies` 单屏 20 条，等待 `onGroupSingleScreenNotifies` / `V2` 推送；8 秒内没有推送或宿主非零 `result` 时返回 `retcode = 1500`，没有待处理通知时宿主是否推送尚未实机确认；`flag` 格式同群请求事件；邀请条目带 `invitor_nick`，`requester_uid` / `invitor_uid` 能换到 QQ 号时附 `requester_uin` / `invitor_uin`（先查缓存，其余一次批量换取）；加群申请带处理人 `actor` / `actor_uid`，尚未处理时 `actor` 为 0；只拉普通通知列表，宿主折叠的可疑申请不在结果里 |
| `get_group_ignored_notifies` / `get_group_ignore_add_request` | 官方 N-API 支持 | 前者同 `get_group_system_msg`，另把邀请列表复制一份到 `InvitedRequest`（同 NapCat）；后者以 `doubt = true` 拉宿主折叠的可疑申请，只返回加群申请列表，`flag` 末尾带 `\|1`；等待推送时按 `doubt` 区分两份列表 |
| `get_group_detail_info` | 官方 N-API 支持 | 宿主群详情原样返回，叠加 `get_group_info` 的规范化字段、`group_all_shut`（全员禁言中为 -1）与 `group_remark`（取群列表备注） |
| `set_group_kick_members` | 官方 N-API 支持 | `group.kickMember(群号, uids, reject_add_request, "")` 一次踢出多人；`user_id` 必须是非空 QQ 号数组，任一 QQ 号换不到 uid 时整个调用返回 1404，不踢任何人 |
| `set_group_portrait` | 官方 N-API 支持 | 图片经 `stage_single_file` 校验并中转到宿主后调 `group.setHeader` |
| `set_group_add_option` / `set_group_search` / `set_group_robot_add_option` | 官方 N-API 支持 | 前两个调 `group.modifyGroupDetailInfoV2`，第三个调 `group.modifyGroupExtInfoV2`，请求为 NapCat 同款完整模板，只标记要改的字段；`add_type` 4 带问题与答案，5 只带问题；后两个动作至少要给一个开关，给 0 也会写入 |
| `set_group_member_invite_policy` / `set_group_new_member_history_visibility` / `set_group_member_permissions` | 官方 N-API 支持 | 先读群详情里当前的 `privilegeFlag` / `groupFlagExt4`，按掩码改写对应位后调 `modifyGroupDetailInfoV2`（成员权限每项单独一次，操作类型 8，值没变的项跳过）；宿主没报当前值时返回 1500，不做修改；中途某项失败时错误信息列出已生效的项 |
| `get_group_share_link` | 官方 N-API 支持 | `group.getJoinGroupLink`，`need_short_url` 缺省是，`src_id` 缺省 73，返回 `{url}`；宿主没给链接时返回 1500 |
| `get_qun_album_list` / `get_group_album_media_list` | 官方 N-API 支持 | `album.getAlbumList` / `getMediaList`，`attach_info` 用于翻页；宿主回包 `response.result` 非零时返回 1500 |
| `set_group_album_media_like` / `cancel_group_album_media_like` / `del_group_album_media` | 官方 N-API 支持 | `album.doQunLike`（点赞对象 id 与动态格式同 NapCat，带 `lloc` 时点单张，否则点整批）与 `album.deleteMedias` |
| `do_group_album_comment` | 官方 N-API 支持 | 带 `lloc` 时评论单张；只带 `batch_id` 时先经 `album.getQunFeedDetail` 取服务端动态与上传者，再调 `album.doQunComment`；宿主没回评论 id 时返回 1500 |
| `get_essence_msg_list` | 官方 N-API 支持 | 两端都走 `group.fetchGroupEssenceList(req, pskey)`，pskey 经 `helper.getPskey` 换取；每页 50 条，按页取到 `isEnd` 或没有新条目为止（最多 20 页，首页之后 25 秒内才继续翻页）；输出 NapCat 字段（`msg_seq`、`msg_random`、`sender_*`、`operator_*`、`content`，`content` 只含文本、表情、图片三类）；宿主能经 `getMsgsBySeqAndCount` 找回原消息时 `message_id` 为本地 id（原消息顺带入库），找不到或整个请求已超过 25 秒时为 0。桌面回包结构与 `pageStart` 语义按开源实现推断 |
| `set_essence_msg` / `delete_essence_msg` | 官方 N-API 支持 | 先经 `msg.getMsgsByMsgId` 取原消息的 `msgSeq` / `msgRandom`，再调 `group.addGroupEssence` / `removeGroupEssence`；宿主找不到原消息时返回 `retcode = 1404`，宿主拒绝时返回其 `wording`；`delete_essence_msg` 不带 `message_id` 时可改用 `group_id`、`msg_seq` 与 `msg_random`（取自 `get_essence_msg_list`），直接移除本地没有记录的精华消息，数字非法时返回 1400；按 `msg_seq` 移除尚未实机验证 |
| `_get_group_notice` | 官方 N-API 支持 | 自动换取群服务 `p_skey` 并等待 `onGetGroupBulletinListResult`（拉取已实测）；桌面宿主没给 `p_skey` 或 8 秒内没有推送时返回 `retcode = 1500` |
| `_send_group_notice` / `_del_group_notice` | 官方 N-API 支持 | 群公告发布（配图经 `stage_single_file` 校验）与删除；`pinned`（默认否）与 `confirm_required`（默认是）接受布尔、0/1 与字符串，透传给 `publishGroupBulletin`；手表版见 4.6 |

### 4.4 账号、好友与系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_login_info` / `get_status` / `get_version_info` / `can_send_image` / `can_send_record` | 已实机验证 | 基础元信息 |
| `get_friend_list` / `get_friends_with_category` | 已实机验证 | 好友列表与分组规范化输出；宿主给出时，分组附 `categorySortId` 与 `onlineCount`，好友附 `sex`、`age` 与 `qid` |
| `get_stranger_info` | 官方 N-API 支持 | 陌生人无 uid 时按 uin 走 `getUserDetailInfoByUin`；`level` 按 crown*64+sun*16+moon*4+star 计算；附 `remark` / `long_nick` / `reg_time` / `area` / `qqLevel`，宿主给出时另附 `status` / `is_vip` / `is_years_vip` / `vip_level`；宿主无年龄时按出生年估算（忽略月日）；`login_days` 无宿主来源，固定为 0；宿主既无资料卡也无详情时返回 `retcode = 1404` |
| `nc_get_user_status` | 官方 N-API 支持 | 从宿主资料里读对方的在线状态，返回 `{status, ext_status}`；资料里没有在线状态时返回 1404；尚未实机验证 |
| `set_friend_add_request` / `send_like` / `delete_friend` / `set_friend_remark` | 官方 N-API 支持 | 好友申请审批、点赞与维护；`set_friend_add_request` 的 `remark` 在同意后调 `setBuddyRemark` 生效，备注失败时报错并注明申请已同意；`delete_friend` 接受 `friend_id` 别名，`temp_block`（拉黑）与 `temp_both_del`（双向删除）透传给 `delBuddy`，缺省均为否（同 NapCat，此前固定双向删除） |
| `set_self_longnick` | 官方 N-API 支持 | 两端调原生 `profile.setLongNick`，读 `longNick`，别名 `long_nick`；宿主拒绝时返回其错误信息，签名长度上限与敏感词拒绝码尚未实机确认 |
| `get_cookies` / `get_credentials` | 官方 N-API 支持 | cookie 为 `uin=o<QQ>; skey=…; p_uin=o<QQ>; p_skey=…`，`bkn` / `csrf_token` 由 skey 按 DJB 计算。桌面 pskey 来自 `tip_off.getPskey`，skey 由 `ticket.forceFetchClientKey` 取 clientkey 后在宿主进程内请求 `ssl.ptlogin2.qq.com/jump` 换取（只跟随 https `*.qq.com` 跳转，整条跳转链 12 秒内完成）；skey 缓存 10 分钟，登录、掉线或被踢时清空；任一票据缺失或为空时返回错误。clientkey 字段名按开源实现推断，宿主能否连通 ptlogin 尚未实机验证 |
| `get_csrf_token` | 官方 N-API 支持 | 由 skey 计算，与 `domain` 无关；skey 取不到时返回错误 |
| `get_online_clients` | 官方 N-API 支持 | 桌面调 `msg.getOnLineDev` 后等待 `onLineDev` 推送，8 秒内没有推送返回 `retcode = 1500`；宿主是否每次调用都推送尚未实机确认 |
| `set_restart` | 已实机验证 | `engine` 优雅重启（宿主 PID 不变） |
| `clean_cache` / `set_qq_avatar` | 官方 N-API 支持 | 媒体缓存清理与受限头像上传 |
| `get_profile_like` | 官方 N-API 支持 | `profile_like.getBuddyProfileLike`；不带 `user_id` 或为本账号时查自己收到的赞，否则查对方；点赞用户附 `uin` |
| `get_doubt_friends_add_request` / `set_doubt_friends_add_request` | 官方 N-API 支持 | 拉取调 `buddy.getDoubtBuddyReq` 后等待 `onDoubtBuddyReqChange` 推送（按 `reqId` 匹配，8 秒内没有推送返回 1500），输出同 NapCat；处理时 `flag` 为申请人 uid，调 `buddy.approvalDoubtBuddyReq`；宿主只有同意接口，`approve` 为否时返回 1501 |
| `set_online_status` / `set_diy_online_status` | 官方 N-API 支持 | 调用 `msg.setStatus`；自定义状态固定 `status` 10、`extStatus` 2000，`face_type` 缺省 `1`，`wording` 缺省一个空格 |
| `get_robot_uin_range` | 官方 N-API 支持 | `robot.getRobotUinRange`，返回 `robotUinRanges` |
| `get_clientkey` | 官方 N-API 支持 | `ticket.forceFetchClientKey`，返回 `{clientkey}`，宿主没给时返回 1500；clientkey 能直接换取网页登录态，只应开放给可信客户端 |
| `translate_en2zh` | 官方 N-API 支持 | `rich_media.translateEnWordToZn`，`words` 必须是字符串数组 |
| `ArkSharePeer` / `send_ark_share` / `ArkShareGroup` / `send_group_ark_share` | 官方 N-API 支持 | 群名片走 `group.getGroupRecommendContactArkJson`，好友名片走 `buddy.getBuddyRecommendContactArkJson(uin, phone_number)`；前两个返回宿主原始结果（同时带 `group_id` 与 `user_id` 时取群），后两个只返回 ark JSON 字符串 |
| `create_collection` / `get_collection_list` | 官方 N-API 支持 | `collection.createNewCollectionItem`（作者为本账号，未登录时报错）与 `collection.getCollectionItemList`（`count` 缺省 50） |
| `set_qq_profile` | 官方 N-API 支持 | `sex` 取 0（未设置）、1（男）、2（女），其他值返回 1400。桌面：改昵称或性别走 `modifyDesktopMiniProfile`（没给出的昵称、签名、性别与生日沿用 `getCoreAndBaseInfo` 读到的当前值），只改签名走 `setLongNick`；空字段视为不修改；修改性别尚未实机验证；带 `company`、`college` 或 `email` 时整个调用返回 1501，不做任何修改。生日字段是否随资料读回尚未实机确认 |

### 4.5 架构边界外动作（显式拒绝 `retcode = 1501`）

| 动作 | 状态 | 原因 |
| :--- | :--- | :--- |
| `send_packet` | 架构边界外不提供 | 原始底层发包超出官方 N-API 边界 |
| `nc_get_packet_status` | 架构边界外不提供 | 私有发包通道状态查询 |
| `get_rkey` / `nc_get_rkey` / `get_rkey_server` | 架构边界外不提供 | 依赖非官方协议签名通道 |
| `set_group_todo` / `complete_group_todo` / `cancel_group_todo` | 架构边界外不提供 | 群待办只能靠原始发包实现 |
| `get_group_honor_info` | 架构边界外不提供 | 两端宿主内核都没有群荣誉榜接口；`getGroupHonorList` 只返回本账号在各群佩戴的荣誉 id，榜单只能抓 qun.qq.com 网页 |
| 带 `company`、`college` 或 `email` 的 `set_qq_profile`（桌面版） | 架构边界外不提供 | 桌面内核的改资料接口 `modifyDesktopMiniProfile` 没有这三个字段，整个调用返回 1501，不做任何修改 |
| `set_group_anonymous` / `set_group_anonymous_ban` | 架构边界外不提供 | 桌面内核只有 `getAnonymousInfo` / `updateAnonymousInfo`，没有匿名开关与匿名禁言；手表内核的 `switchAnonymousChat` 对应的匿名功能已在服务端下线 |
| `set_group_special_title` | 架构边界外不提供 | 两端没有可确认的群专属头衔设置接口（桌面 wrapper 的 `setIdentityTitleInfo` 语义与参数没有公开来源，未接入），NapCat 靠原始 OIDB 包实现 |

宿主内核缺少某个动作所调用的服务或方法时同样返回 1501，错误信息写明 `服务.方法`；桌面版收发与撤回消息、合并转发、媒体下载、好友列表等基础接口缺失时返回 1500。

未路由的动作名返回 `retcode = 1404`（v11 规范的「API 不存在」）。动作执行后 HTTP 状态码一律为 200，结果看 `retcode`；请求在执行动作前被拒绝时返回以下状态码：

| HTTP 状态码 | 情形 |
| :--- | :--- |
| 400 | 请求体无法解析（`retcode` 为 1400） |
| 401 | 没有带 token |
| 403 | token 错误；来源不在 `allowed_ips` 内；浏览器跨站请求；未设 token 时用回环地址以外的主机名访问 |
| 413 | 请求体超过 72 MiB |
| 503 | 适配器正在停止 |

### 4.6 手表版（`host.kind = "watch"`）额外拒绝的动作（`retcode = 1501`）

下列动作在手表版直接返回 1501，错误信息写明原因。表中未列出的动作与桌面版一致。

| 动作 | 原因 |
| :--- | :--- |
| `send_like` / `get_profile_like` | 内核没有点赞服务，只能发 OIDB 0x7e5 原始包 |
| `send_poke` / `group_poke` / `friend_poke` | 内核没有戳一戳接口，只能发 OIDB 0xed3 原始包 |
| 带 `company` 或 `college` 的 `set_qq_profile` | 宿主没有这两个字段的写接口，整个调用返回 1501，不做任何修改 |
| `send_online_folder`、`files` 含目录的 `create_flash_task` | 手表端桥只能逐个中转文件，整个目录送不到宿主；宿主内核是否支持发送文件夹未核实 |

手表版走宿主原生接口、与桌面版实现方式不同的动作：

| 动作 | 手表版实现 |
| :--- | :--- |
| `get_cookies` / `get_csrf_token` / `get_credentials` | `ITicketRuntimeService.getPskey` 换取 pskey，过期时等待宿主刷新，刷新失败时返回宿主给出的错误；skey 取 `ITicketRuntimeService.getLocalTicket(account, 4096)` 的本地缓存票据，宿主没有时返回错误 |
| `_get_group_notice` / `_send_group_notice` / `_del_group_notice` | 内核群公告接口带 pskey 调用，配图先中转到宿主再上传；`pinned` 写入 `GroupBulletinPublishReq.pinned` 生效，发布请求没有 `confirmRequired` 字段，`confirm_required` 在手表版不生效 |
| `ocr_image` | `rich_media.getScreenOCR`，图片先中转到宿主 |
| `set_qq_profile` | 依次修改性别与邮箱、昵称、签名：性别与邮箱一起改写宿主资料记录后调 `modifySelfProfile`，资料记录没有对应字段时返回 1501，昵称 `setNickName`，签名 `setLongNick`；中途某步失败时报错信息列出已生效的字段 |
| 快捷登录（WebUI） | 列出手表应用保存过的账号，未登录时按应用自己的「以该账号登录」路径恢复仍有效的会话；已登录其他账号时先登出再切换 |

4.1 至 4.4 里按 NapCat 补齐的动作在手表版调用同名内核接口，内核没有对应服务或方法时返回 1501；中转到手表的文件名由桥生成，闪传文件集里的条目名不保留原文件名。以上手表版路径尚待真实账号验证。

### 4.7 启动后自动快捷登录

宿主启动后停在登录页时，`engine` 先等待约 15 秒，期间无人扫码且宿主没有自行恢复登录，就对保存过的账号快捷登录一次。两端规则相同：桌面版调 `quickLoginWithUin`，手表版走 4.6 所列的快捷登录路径。宿主没有可用的快捷登录账号时，仍按原流程扫码登录。

| `[host]` 配置 | 行为 |
| :--- | :--- |
| `auto_login = true`（默认） | 恰好一个账号支持快捷登录时登录该账号 |
| `auto_login_uin = 10001` | 只登录指定的账号，用于保存了多个账号的情况 |
| `auto_login = false` | 关闭自动快捷登录 |

- **次数**：每次宿主启动最多尝试一次，失败后不再重试。宿主进程启动后只要登录过、扫过码或发起过快捷登录，桥就会记下并随登录页事件上报，`engine` 单独重启或桥重连后据此不再尝试。
- **不介入的情况**：二维码已扫描、已在控制台点击快捷登录、账号被踢下线或已退出登录。被踢下线后需到控制台重新登录；容器、主机或宿主进程重启算一次新的启动。
- **告警**：宿主拒绝登录、60 秒内没有完成登录、多个账号支持快捷登录却未指定、保存的账号都不支持快捷登录，以及指定的账号不可用时，产生告警 `auto_login_failed` 并附原因，登录成功后自动确认。未指定账号且本机没有保存过账号时不产生告警。

桌面版已实机验证（重启宿主后约 17 秒登录成功，单独重启 `engine` 不再触发），手表版尚未实机验证。

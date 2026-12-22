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
| 未知 CQ 码与未知消息段 | 官方 N-API 支持 | 字符串格式里未知类型的 CQ 码返回 `retcode = 1400`（`unsupported segment type: <类型>`），已知类型参数非法（如 `at` 的 `qq` 不是数字）返回 1400 `malformed <类型> segment`，与数组格式的未知段、非法段一致；go-cqhttp / NapCat 遇未知元素跳过并告警。不闭合、类型为空或参数缺 `=` 的片段仍按字面文本发送 |

## 2. 消息段支持

| 消息段 | 收 | 发 | 状态 | 说明 |
| :--- | :---: | :---: | :--- | :--- |
| `text` | 是 | 是 | 已实机验证 | 原生文本段与 CQ 编解码 |
| `at` (`qq` / `all`) | 是 | 是 | 已实机验证 | 群成员 UIN 与全体成员；入站一条消息里的所有 @ 合并成一次 uid→UIN 查询 |
| `reply` | 是 | 是 | 官方 N-API 支持 | 自动映射 `onebot_id` 与原生 `msgSeq`（基础映射已实测）；入站 `replayMsgId` 为 0 时改用 `sourceMsgIdInRecords`，库里查不到原消息且带 `replayMsgSeq` 时，群聊经 `msg.getSingleMsg` 按 seq 回查（回包 `msgSeq` 必须一致，命中的原消息顺带入库，不上报事件），每条入站消息最多回查一次，私聊不做 seq 回查；回退路径尚未实机验证 |
| `image` (`summary` / `sub_type`) | 是 | 是 | 已实机验证 | 支持本地文件、`http(s)://`、`base64://` 与 `/media` 代理；入站 `file` 只在文件名为宿主 `<md5>.<扩展名>` 时保留原名，其余图片、语音、视频、文件一律为 `<native_msg_id>:<element_id>`（数组格式与 `raw_message` 一致），文件原名放 `name` |
| `face` | 是 | 是 | 已实机验证 | 系统表情 `id` 双向映射（含 CQ 码） |
| `mface` | 是 | 是 | 官方 N-API 支持 | 商城表情 `emoji_id` / `emoji_package_id` / `key` / `summary` |
| `record` | 是 | 是 | 已实机验证 | 内置 SILK 编解码（进程外运行），按 SILK 帧数计算时长；MP3 / WAV / OGG 等需 `ffmpeg` |
| `video` | 是 | 是 | 已实机验证 | 支持本地/URL 发送与 MP4 `mvhd` 时长探测；无 `ffmpeg` 时使用内置缩略图 |
| `file` | 是 | 是 | 已实机验证 | 收发均带 `file_id`（群文件即群文件系统 ID）与 `file_size` |
| `forward` / `node` | 是 | 是 | 官方 N-API 支持 | 收：入站时经 `getMultiMsg` 展开，`data.id` 为引擎生成的转发 ID，`data.content` 内联节点（嵌套最多 8 层；同一条消息的所有卡片共用 300 节点、15 秒与 1 MiB 预算，同时最多展开 2 条消息，库里已内联过的 `resId` 不再展开；超出、闸门已满或宿主拒绝时该卡只给 `id`，可再经 `get_forward_msg` 实时拉取）；发：<=100 节点自定义合并转发（含事务回滚），节点 `name` / `uin` 暂被忽略，统一以 Bot 身份显示 |
| `json` | 是 | 是 | 官方 N-API 支持 | 与合并转发卡片自动分流 |

## 3. 事件上报支持

| 事件 (`post_type` / `notice_type` / `request_type`) | 状态 | 说明 |
| :--- | :--- | :--- |
| `meta_event`: `lifecycle.connect` / `heartbeat` | 已实机验证 | 按适配器心跳周期独立触发 |
| `message`: `private` (`friend` / `group`) / `group` (`normal`) | 已实机验证 | 附带 `card`、`role`、`message_seq`、`temp_source`；`sender.nickname` 为 QQ 昵称、`sender.card` 为群名片；群消息附带宿主 `peerName` 给出的 `group_name`（NapCat 扩展字段，宿主未给时省略）；群消息发送者 uid 未缓存时按群拉取一次成员列表并写入整批 uid↔uin（每群 60 秒冷却），仍解析不出的计入状态页 `dropped_unresolved`（成员列表兜底尚未实机验证） |
| `notice`: `group_recall` / `friend_recall` | 已实机验证 | 撤回事件同步更新本地状态；同一条消息只在首次标记撤回时上报一次，手表无 `operatorUid` 的兜底撤回推迟 1.5 秒让带操作者的灰条先上报（去重与延迟尚未实机复验） |
| `notice`: `group_increase` / `group_admin` / `group_upload` | 官方 N-API 支持 | 经 `bridge.js` 群与文件监听转发；`group_increase` 的 `sub_type` 按灰条 `memberAdd.showType` 判定：2–7（扫码、邀请）记 `invite` 并取邀请人为 `operator_id`（3、7 的邀请人与 4、6 在灰条缺少成员 uid 时的入群者为本账号），其余记 `approve`，8（已是成员）不上报；`showType` 序号与各分支字段路径来自宿主枚举定义，尚无实机样本 |
| `notice`: `group_ban` | 官方 N-API 支持 | 来自禁言灰条；全员禁言上报 `user_id` 0、`duration` -1，解除记 `lift_ban`、`duration` 0；灰条成员与操作者 uid 未缓存时按群拉取成员列表补全 |
| `notice`: `group_card` | 官方 N-API 支持 | 来源为 `onMemberInfoChange` 成员快照与收到的群消息 `sendMemberName`，与本地记录的上一次名片比较，仅在真实变化时上报；某成员首次被观察到时只记录不上报，旧时间戳的快照不覆盖新记录 |
| `notice`: `group_decrease` | 官方 N-API 支持 | 来自群系统通知（踢出、被踢、退群）；宿主只向管理员和被踢账号推送这类通知，普通成员身份下看不到他人退群或被踢 |
| `notice`: `essence` | 官方 N-API 支持 | `add` 来自精华灰条：两端 JSON 灰条 busiId 2401（从 `jsonStr` 链接取 `msgSeq` / `msgRandom`，经 `getMsgsBySeqAndCount` 回查原消息得到 `message_id` 与 `sender_id`；`operator_id` 取灰条中不是发送者的用户，灰条没有用户时查精华列表第一页，仍查不到时记为发送者）；手表另认 subtype 7 `essenceElement`，`isSetEssence` 为 0 或 `false` 记为 `delete`、非零或 `true` 记为 `add`（无操作者信息，`operator_id` 记为发送者），字段缺失或无法识别时不上报。宿主找不回原消息或发送者时不上报。`onGroupEssenceListChange` 只带群号，不产生事件，因此桌面不上报 `delete`。2401 灰条的 `jsonStr` 结构依开源实现推断，尚无实机样本 |
| `notice`: `friend_add` / `notify` (`poke`) | 官方 N-API 支持 | 覆盖好友添加与戳一戳 |
| `notice`: `notify` (`input_status`) | 官方 N-API 支持 | 两端监听 `onInputStatusPush`；`fromUin` 兼容数字 uin 与 `u_` uid，`event_type` 与 `status_text` 原样透传，私聊时 `group_id` 为 0（同 NapCat）；推送字段形态与自身输入是否回显尚无实机样本 |
| `notice`: `group_msg_emoji_like` | 官方 N-API 支持 | 仅覆盖他人对本账号消息的回应：解析 templId 10382 灰条，`<qq jp>` 为操作者、`<url msgseq>` 在本地该群最近 500 条消息内按 seq 回查 `message_id`、`<face id>` 为表情；回查不到原消息时不上报。他人消息上的回应宿主不推送灰条，无法上报。10382 XML 结构依开源实现推断，尚无实机样本 |
| `request`: `friend` / `group` (`add` / `invite`) | 官方 N-API 支持 | 生成 `flag` 供审批动作消费；群请求 `flag` 为 `seq\|通知类型\|群号`，来自宿主可疑请求列表（`doubt`）时追加 `\|1`。桌面另监听 `onGroupNotifiesUpdatedV2`，`onGroupSingleScreenNotifiesV2` 取 seq 之后的第一个数组作为通知列表（参数顺序按手表内核签名推断） |

## 4. 动作支持矩阵

### 4.1 基础消息与扩展消息

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `send_private_msg` / `send_group_msg` / `send_msg` | 已实机验证 | 兼容消息段数组、CQ 字符串与 `auto_escape` |
| `delete_msg` / `get_msg` | 已实机验证 | 基于 `redb` 持久映射与原生拉取；配置 `[storage] retain_days` 后，超过天数的消息连同索引与媒体缓存每小时清理一次，之后按其 `message_id` 查询返回未找到（默认不清理） |
| `get_forward_msg` | 官方 N-API 支持 | `id` 接受转发段的 `id`（`<message_id>` 或嵌套的 `<message_id>_<节点 msgId>`）、所在消息的 `message_id` 与宿主 `resId`；已入站展开的卡片直接从库返回，否则实时拉取，宿主拒绝时返回 `retcode = 1500` 并带宿主错误信息。每个节点含 `time`、`user_id`、`sender{user_id,nickname}`、`message`（嵌套转发内联）、`content`（嵌套转发只给 `id`）、`raw_message`；节点内媒体带 `/media` URL，经 `downloadRichMedia` 按节点 msgId 取回 |
| `send_group_forward_msg` / `send_private_forward_msg` / `send_forward_msg` | 已实机验证 | 自定义节点上限 100 |
| `get_group_msg_history` / `get_friend_msg_history` | 官方 N-API 支持 | 缺省 `message_seq` 走 `getAioFirstViewLatestMsgs`，带锚点走 `getMsgsBySeqAndCount` 并回填 `onebot_id`（基础拉取已实测）；历史消息里的 `at` 与 `reply` 同入站一样解析出 QQ 号与 `message_id`，同批消息按 `msgSeq` 升序入库，批内被引用的消息先入库，返回顺序不变；引用解析尚未实机验证 |
| `mark_msg_as_read` / `mark_group_msg_as_read` / `mark_private_msg_as_read` | 已实机验证 | 调用 `setMsgRead` |
| `set_msg_emoji_like` / `fetch_emoji_like` | 官方 N-API 支持 | 表情回应设置与拉取（系统表情回应已实测）；`emoji_id` 超过 3 位按 Unicode 表情传 `emojiType` 2，其余传 1，`fetch_emoji_like` 可用 `emojiType` 覆盖；兼容 NapCat 参数名 `emojiId`；原消息没有 `msgSeq` 时返回 `retcode = 1404`。`emojiType` 2 尚未实机验证 |
| `forward_friend_single_msg` / `forward_group_single_msg` | 已实机验证 | 单条消息转发（真实 `Map` 参数） |
| `send_poke` / `group_poke` / `friend_poke` | 已实机验证 | 调用 `sendNudge(peer, 目标 UIN, 群号或好友 UIN)` |
| `ocr_image` / `.ocr_image` | 官方 N-API 支持 | 经 `stage_single_file` 隔离校验后走 `rich_media.getScreenOCR`；桌面在回包没有识别结果时等待 `onQQScreenOCRComplete`，10 秒内没有推送返回 `retcode = 1500`，宿主非零 `result` 同样返回 1500；推送等待与超时报错尚未实机验证 |
| `set_input_status` | 官方 N-API 支持 | 调用 `sendShowInputStatusReq` |

### 4.2 媒体与群文件系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_image` | 已实机验证 | 支持按消息段 `file`（`<md5>.<扩展名>` 或 `native_msg_id:element_id`）/ `md5` 查询并返回 `/media` URL；发送者自定的文件名不作查询键 |
| `get_file` | 已实机验证 | 按消息段 `file` / `file_id` / `md5` 查询，返回本地缓存路径、鉴权 `/media` URL 与元数据 |
| `get_record` | 官方 N-API 支持 | 同 `get_file`（基础查询已实测）；`out_format` 输出 SILK 以外格式需 `ffmpeg`，转码后 `file`、`file_size`、`file_name`（换扩展名）指向转码文件且不带 `url`（`/media` 只提供原始 SILK）；转码路径尚未实机验证 |
| `upload_private_file` / `upload_group_file` | 已实机验证 | 按文件大小放宽发送确认等待，返回 `file_id`；`folder` / `folder_id` 指定群目录 |
| `get_group_file_system_info` | 官方 N-API 支持 | 走 `getRichMediaService()` 容量与文件计数（基础查询已实测）；两端宿主都没有文件数上限字段，`limit_count` 省略不填；桌面 `batchGetGroupFileCount` 失败时返回错误，不再记为 0 |
| `get_group_root_files` / `get_group_files_by_folder` | 官方 N-API 支持 | 走 `getGroupFileList` + `onGroupFileInfoUpdate`（拉取真实群文件列表已实测）；桌面 8 秒内没有推送时返回 `retcode = 1500`，空目录时宿主是否推送尚未实机确认；每页 50 条，按 `nextIndex` 翻页到 `isEnd`，最多 40 页、总耗时 35 秒，超出返回错误；`file_count` 限制返回条数，`folder` 为 `folder_id` 的别名；宿主非零 `retCode` 返回错误。翻页尚未实机验证 |
| `get_group_file_url` | 已实机验证 | 按 `file_id` 返回 `/media` URL；仅限以消息形式出现过的文件，只在群文件列表中出现的文件返回 `1404` |
| `create_group_file_folder` / `delete_group_folder` / `rename_group_folder` | 官方 N-API 支持 | 群目录管理 |
| `delete_group_file` / `rename_group_file` | 已实机验证 | 兼容 NapCat 参数名（`current_parent_directory` 等） |
| `move_group_file` / `trans_group_file` | 官方 N-API 支持 | 群文件移动与转永久 |

### 4.3 群管理、群资料、精华与公告

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_group_list` | 已实机验证 | 身份缓存 + 实时刷新；宿主登录后从未推送过群列表且等待超时时报错 |
| `get_group_member_list` / `get_group_member_info` | 官方 N-API 支持 | 成员含 go-cqhttp 全字段（`join_time` / `last_sent_time` / `level` / `title` / `title_expire_time` / `shut_up_timestamp`）；`no_cache` 透传宿主 `getAllMemberList` forceFetch，每群 60 秒内最多强刷一次，冷却期内返回宿主缓存；宿主返回非零 `errCode` 时报错；`get_group_member_info` 缓存未命中时强制刷新重试一次（同样受上述冷却限制），并合并陌生人资料的 `sex` / `age` / `area`；成员记录本身无性别/年龄/地区 |
| `set_group_ban` / `set_group_kick` / `set_group_card` / `set_group_name` | 已实机验证 | 基础群管 |
| `set_group_add_request` | 官方 N-API 支持 | 两端调 `group.operateSysNotify(doubt, {operateType, targetMsg: {seq, type, groupCode, postscript}})`，`doubt` 取自 `flag` 末尾的 `\|1`，拒绝理由放 `postscript`（桌面为空时填一个空格）；缺通知类型与群号的旧 `flag` 直接报错 |
| `get_group_info` / `get_group_info_ex` | 已实机验证 | 合并 `getGroupDetailInfo` 与群列表摘要并规范化输出；两者都取不到时返回 `retcode = 1404` |
| `set_group_whole_ban` / `set_group_admin` / `set_group_leave` / `set_group_remark` | 官方 N-API 支持 | 扩展群权限与备注管理 |
| `get_group_at_all_remain` / `get_group_shut_list` | 已实机验证 | 全员余量与禁言列表 |
| `get_group_system_msg` | 官方 N-API 支持 | `getSingleScreenNotifies` 单屏 20 条，等待 `onGroupSingleScreenNotifies` / `V2` 推送；8 秒内没有推送或宿主非零 `result` 时返回 `retcode = 1500`，没有待处理通知时宿主是否推送尚未实机确认；`flag` 格式同群请求事件；条目带 `invitor_nick`，`requester_uid` / `invitor_uid` 能换到 QQ 号时附 `requester_uin` / `invitor_uin`（先查缓存，其余一次批量换取）；只拉普通通知列表，宿主折叠的可疑申请不在结果里 |
| `get_essence_msg_list` | 官方 N-API 支持 | 两端都走 `group.fetchGroupEssenceList(req, pskey)`，pskey 经 `helper.getPskey` 换取；每页 50 条，按页取到 `isEnd` 或没有新条目为止（最多 20 页，首页之后 25 秒内才继续翻页）；输出 NapCat 字段（`msg_seq`、`msg_random`、`sender_*`、`operator_*`、`content`，`content` 只含文本、表情、图片三类）；宿主能经 `getMsgsBySeqAndCount` 找回原消息时 `message_id` 为本地 id（原消息顺带入库），找不到或整个请求已超过 25 秒时为 0。桌面回包结构与 `pageStart` 语义按开源实现推断 |
| `set_essence_msg` / `delete_essence_msg` | 官方 N-API 支持 | 先经 `msg.getMsgsByMsgId` 取原消息的 `msgSeq` / `msgRandom`，再调 `group.addGroupEssence` / `removeGroupEssence`；宿主找不到原消息时返回 `retcode = 1404`，宿主拒绝时返回其 `wording` |
| `_get_group_notice` | 官方 N-API 支持 | 自动换取群服务 `p_skey` 并等待 `onGetGroupBulletinListResult`（拉取已实测）；桌面宿主没给 `p_skey` 或 8 秒内没有推送时返回 `retcode = 1500` |
| `_send_group_notice` / `_del_group_notice` | 官方 N-API 支持 | 群公告发布（配图经 `stage_single_file` 校验）与删除；`pinned`（默认否）与 `confirm_required`（默认是）接受布尔、0/1 与字符串，透传给 `publishGroupBulletin`；手表版见 4.6 |

### 4.4 账号、好友与系统

| 动作 | 状态 | 说明 |
| :--- | :--- | :--- |
| `get_login_info` / `get_status` / `get_version_info` / `can_send_image` / `can_send_record` | 已实机验证 | 基础元信息 |
| `get_friend_list` / `get_friends_with_category` | 已实机验证 | 好友列表与分组规范化输出 |
| `get_stranger_info` | 官方 N-API 支持 | 陌生人无 uid 时按 uin 走 `getUserDetailInfoByUin`；`level` 按 crown*64+sun*16+moon*4+star 计算；附 `remark` / `long_nick` / `reg_time` / `area`；宿主无年龄时按出生年估算（忽略月日）；`login_days` 无宿主来源，固定为 0；宿主既无资料卡也无详情时返回 `retcode = 1404` |
| `set_friend_add_request` / `send_like` / `delete_friend` / `set_friend_remark` | 官方 N-API 支持 | 好友申请审批、点赞与维护；`set_friend_add_request` 的 `remark` 在同意后调 `setBuddyRemark` 生效，备注失败时报错并注明申请已同意；`delete_friend` 接受 `friend_id` 别名，`temp_block`（拉黑）与 `temp_both_del`（双向删除）透传给 `delBuddy`，缺省均为否（同 NapCat，此前固定双向删除） |
| `set_self_longnick` | 官方 N-API 支持 | 两端调原生 `profile.setLongNick`，读 `longNick`，别名 `long_nick`；宿主拒绝时返回其错误信息，签名长度上限与敏感词拒绝码尚未实机确认 |
| `get_cookies` / `get_credentials` | 官方 N-API 支持 | cookie 为 `uin=o<QQ>; skey=…; p_uin=o<QQ>; p_skey=…`，`bkn` / `csrf_token` 由 skey 按 DJB 计算。桌面 pskey 来自 `tip_off.getPskey`，skey 由 `ticket.forceFetchClientKey` 取 clientkey 后在宿主进程内请求 `ssl.ptlogin2.qq.com/jump` 换取（只跟随 https `*.qq.com` 跳转，整条跳转链 12 秒内完成）；skey 缓存 10 分钟，登录、掉线或被踢时清空；任一票据缺失或为空时返回错误。clientkey 字段名按开源实现推断，宿主能否连通 ptlogin 尚未实机验证 |
| `get_csrf_token` | 官方 N-API 支持 | 由 skey 计算，与 `domain` 无关；skey 取不到时返回错误 |
| `get_online_clients` | 官方 N-API 支持 | 桌面调 `msg.getOnLineDev` 后等待 `onLineDev` 推送，8 秒内没有推送返回 `retcode = 1500`；宿主是否每次调用都推送尚未实机确认 |
| `set_restart` | 已实机验证 | `engine` 优雅重启（宿主 PID 不变） |
| `clean_cache` / `set_qq_avatar` | 官方 N-API 支持 | 媒体缓存清理与受限头像上传 |
| `set_qq_profile` | 官方 N-API 支持 | 桌面：改昵称走 `modifyDesktopMiniProfile`（签名、性别、生日沿用 `getCoreAndBaseInfo` 读到的当前值），只改签名走 `setLongNick`；空字段视为不修改；带 `company`、`college` 或 `email` 时整个调用返回 1501，不做任何修改。生日字段是否随资料读回尚未实机确认 |

### 4.5 架构边界外动作（显式拒绝 `retcode = 1501`）

| 动作 | 状态 | 原因 |
| :--- | :--- | :--- |
| `send_packet` | 架构边界外不提供 | 原始底层发包超出官方 N-API 边界 |
| `nc_get_packet_status` | 架构边界外不提供 | 私有发包通道状态查询 |
| `get_rkey` | 架构边界外不提供 | 依赖非官方协议签名通道 |
| `get_group_honor_info` | 架构边界外不提供 | 两端宿主内核都没有群荣誉榜接口；`getGroupHonorList` 只返回本账号在各群佩戴的荣誉 id，榜单只能抓 qun.qq.com 网页 |
| 带 `company`、`college` 或 `email` 的 `set_qq_profile`（桌面版） | 架构边界外不提供 | 桌面内核的改资料接口 `modifyDesktopMiniProfile` 没有这三个字段，整个调用返回 1501，不做任何修改 |
| `set_group_anonymous` / `set_group_anonymous_ban` | 架构边界外不提供 | 桌面内核只有 `getAnonymousInfo` / `updateAnonymousInfo`，没有匿名开关与匿名禁言；手表内核的 `switchAnonymousChat` 对应的匿名功能已在服务端下线 |
| `set_group_special_title` | 架构边界外不提供 | 两端没有可确认的群专属头衔设置接口（桌面 wrapper 的 `setIdentityTitleInfo` 语义与参数没有公开来源，未接入），NapCat 靠原始 OIDB 包实现 |

未路由的动作名返回 `retcode = 1404`（v11 规范的「API 不存在」）；动作结果看 `retcode`，HTTP 状态码为 200，只有鉴权失败和请求体无法解析时返回 4xx。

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
| `get_cookies` / `get_csrf_token` / `get_credentials` | `ITicketRuntimeService.getPskey` 换取 pskey，过期时等待宿主刷新，刷新失败时返回宿主给出的错误；skey 取 `ITicketRuntimeService.getLocalTicket(account, 4096)` 的本地缓存票据，宿主没有时返回错误 |
| `_get_group_notice` / `_send_group_notice` / `_del_group_notice` | 内核群公告接口带 pskey 调用，配图先中转到宿主再上传；`pinned` 写入 `GroupBulletinPublishReq.pinned` 生效，发布请求没有 `confirmRequired` 字段，`confirm_required` 在手表版不生效 |
| `ocr_image` | `rich_media.getScreenOCR`，图片先中转到宿主 |
| `set_qq_profile` | 按邮箱、昵称、签名顺序依次调用：邮箱改写宿主资料记录后 `modifySelfProfile`，昵称 `setNickName`，签名 `setLongNick`；中途某步失败时报错信息列出已生效的字段 |
| 快捷登录（WebUI） | 列出手表应用保存过的账号，未登录时按应用自己的「以该账号登录」路径恢复仍有效的会话；已登录其他账号时先登出再切换 |

以上手表版路径尚待真实账号验证。

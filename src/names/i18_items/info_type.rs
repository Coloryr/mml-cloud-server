/// 信息类型
///
/// 预定义的一般信息种类，经 [`i18`](crate::names::i18) 转换为对应语言的字符串。
#[derive(Clone, Debug)]
pub enum InfoType {
    /// 独立云同步服务器已开始监听。
    CloudServerStart {
        /// 实际监听地址。
        address: String,
    },
    /// 独立云同步服务器的连接链接，每个客户端密钥一条。
    CloudServerLink {
        /// 客户端密钥的短标识，只用于区分不同客户端。
        client: String,
        /// 可直接粘贴进启动器的链接。
        link: String,
    },
    /// 连接链接的用法提示。
    CloudServerLinkHelp,
    /// 云同步服务器管理命令：用法说明。
    CloudServerCliHelp,
    /// 云同步服务器管理命令：已进入交互控制台。
    CloudServerCliConsole,
    /// 云同步服务器管理命令：控制台命令列表。
    CloudServerCliConsoleHelp,
    /// 云同步服务器管理命令：新增账户时提示输入名称。
    CloudServerCliNamePrompt,
    /// 云同步服务器管理命令：新增账户时提示输入配额。
    CloudServerCliQuotaPrompt,
    /// 云同步服务器管理命令：收到停止命令，正在关闭。
    CloudServerCliStopping,
    /// 云同步服务器管理命令：初始化配置文件。
    CloudServerCliInit {
        /// 配置文件路径。
        path: String,
        /// 生成的客户端密钥。
        key: String,
    },
    /// 云同步服务器管理命令：账户列表表头。
    CloudServerCliAccountsHeader,
    /// 云同步服务器管理命令：账户列表的一行。
    CloudServerCliAccount {
        /// 账户显示名，没填时是短横线。
        name: String,
        /// 客户端密钥。
        key: String,
        /// 已格式化的配额。
        quota: String,
        /// 已格式化的已用空间。
        used: String,
    },
    /// 云同步服务器管理命令：没有账户。
    CloudServerCliNoAccounts,
    /// 云同步服务器管理命令：新增账户。
    CloudServerCliAccountAdded {
        /// 账户显示名，没填时是短横线。
        name: String,
        /// 客户端密钥。
        key: String,
        /// 已格式化的配额。
        quota: String,
    },
    /// 云同步服务器管理命令：移除账户。
    CloudServerCliAccountRemoved {
        /// 客户端密钥。
        key: String,
    },
    /// 云同步服务器管理命令：修改配额。
    CloudServerCliQuota {
        /// 客户端密钥。
        key: String,
        /// 已格式化的配额。
        quota: String,
    },
    /// 云同步服务器管理命令：空间汇总。
    CloudServerCliSpace {
        /// 已格式化的总占用。
        used: String,
        /// 已格式化的总配额。
        quota: String,
        /// 已格式化的剩余空间。
        free: String,
    },
    /// 云同步服务器管理命令：生成的密钥。
    CloudServerCliKey {
        /// 密钥文本。
        key: String,
    },
    /// 云同步服务器管理命令：已删除账户数据。
    CloudServerCliPurged {
        /// 客户端密钥。
        key: String,
    },
    /// 启动器核心启动，文案里带版本号
    CoreStart,
    /// 启动器核心停止
    CoreStop,

    /// 临时文件
    TempFile,
    /// 下载的 Python 运行环境，下载任务里显示的名字
    PythonRuntime,
    /// 下载的 RenderDoc，下载任务里显示的名字
    RenderDoc,

    /// 接管了一个 MMC 实例，带实例名
    AdoptMmcInstance {
        /// 实例名，取 MMC 配置或目录名
        name: String,
    },

    /// 旧版分组文件已并入分组表，带新建分组数 / 归入实例数
    ImportLegacyGroups {
        /// 新建的分组数
        groups: usize,
        /// 归入分组的实例数
        instances: usize,
    },

    /// 统计文件已读取：文件大小、累计启动次数与运行段条数
    ///
    /// 排查"统计被空文件盖掉"时，这一行能直接看出读到的到底是哪一份文件。
    GameCountLoad {
        /// 读到的文件大小，单位字节
        size: u64,
        /// 累计启动次数
        launch: i64,
        /// 运行段条数，含所有实例
        runs: usize,
    },
    /// 统计文件已保存：写出后的大小，单位字节
    GameCountSave {
        /// 写入后的大小，单位字节
        size: u64,
    },
    /// 统计文件在运行期间被外部替换过，本次不覆盖
    GameCountKeepOuter,
    /// 磁盘上的统计比内存里的还多，本次不覆盖
    GameCountKeepBigger {
        /// 磁盘上那份的累计启动次数
        disk: i64,
        /// 内存里这份的累计启动次数
        mem: i64,
    },

    /// 旧 JSON 下载索引已导入新库：模组 / 资源包条数与跳过条数
    DownloadIndexMigrated {
        /// 导入的模组记录数
        mods: usize,
        /// 导入的资源包记录数
        resourcepacks: usize,
        /// 记录不完整、跳过的条数
        failed: usize,
    },

    /// 旧下载索引导入失败，文件保持原样
    DownloadIndexImportFailed {
        /// 旧文件名
        file: String,
        /// 错误描述
        error: String,
    },

    /// 下载任务结束：总数 / 成功数 / 失败数
    DownloadTaskDone {
        /// 文件总数
        total: usize,
        /// 成功数
        completed: usize,
        /// 失败数
        failed: usize,
    },

    /// 代理描述：手动代理，带类型 / 地址 / 端口与是否认证
    ProxyUser {
        /// 代理类型名，如 `http` / `socks5`
        kind: String,
        /// 代理地址
        ip: String,
        /// 代理端口
        port: u16,
        /// 代理是否带用户名密码
        auth: bool,
    },
    /// 代理描述：禁用代理
    ProxyNone,
    /// 代理描述：跟随系统
    ProxyAuto,

    /// HTTP 客户端已初始化，带通用 / 登录两个客户端的代理描述
    HttpClientInit {
        /// 通用客户端的代理描述
        work: String,
        /// 登录客户端的代理描述
        login: String,
    },
    /// HTTP 客户端重启，带被中断的在途请求世代号
    HttpClientRestart {
        /// 世代号，每次重启递增
        generation: u64,
    },
    /// HTTP 客户端重启完成，字段同 [`InfoType::HttpClientInit`]
    HttpClientRestartDone {
        /// 通用客户端的代理描述
        work: String,
        /// 登录客户端的代理描述
        login: String,
    },
    /// 已通知运行中的启动器实例，带 IPC 端口
    IpcNotifyExisting {
        /// IPC 服务端口
        port: u16,
    },
    /// 通知运行中的实例失败，改为启动新的 IPC 服务，带端口
    IpcNotifyExistingFailed {
        /// IPC 服务端口
        port: u16,
    },
    /// IPC 服务已启动，带监听端口
    IpcServerStart {
        /// 监听端口
        port: u16,
    },
    /// 有一个 IPC 客户端连上，带对端地址
    IpcClientConnected {
        /// 对端地址，形如 `127.0.0.1:12345`
        addr: String,
    },
    /// 收到未知类型的 IPC 消息，带消息类型号
    IpcUnknownMessageType {
        /// 消息类型号
        msg_type: i32,
    },
    /// 已运行实例请求显示主窗口
    IpcLauncherShowWindow,
    /// 游戏通道已绑定，带实例 ID
    IpcGameChannelBound {
        /// 实例 ID
        guid: String,
    },

    /// 手柄已连上，带系统给出的手柄名
    GamepadConnected {
        /// 系统给出的手柄名称
        name: String,
    },
    /// 手柄已断开，带系统给出的手柄名
    GamepadDisconnected {
        /// 系统给出的手柄名称
        name: String,
    },
    /// 手柄读取后端初始化失败
    GamepadInitFailed {
        /// 失败原因
        error: String,
    },
    /// 手柄映射目录里没有可用配置
    GamepadMapUnavailable {
        /// 配置目录路径
        path: String,
    },
    /// 手柄映射配置不可用，带路径与原因
    GamepadMapLoadFailed {
        /// 配置文件路径
        path: String,
        /// 失败原因
        error: String,
    },
    /// 手柄映射已写出默认配置
    GamepadMapDefaultWritten {
        /// 配置文件路径
        path: String,
    },
    /// 手柄映射已加载，带生效的配置文件路径
    GamepadMapLoaded {
        /// 配置文件路径
        path: String,
    },
    /// 开始向某个游戏实例转发手柄输入
    GamepadForwardStart {
        /// 游戏实例 ID
        uuid: String,
    },
}

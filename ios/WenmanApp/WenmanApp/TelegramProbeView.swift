import SwiftUI

struct TelegramProbeView: View {
    @StateObject private var model = TelegramProbeModel()
    @State private var loginMode = 0

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    header
                    errorSection
                    configSection
                    if model.isSignedIn {
                        accountSection
                        channelSection
                    } else {
                        loginSection
                    }
                    footer
                }
                .padding(20)
            }
            .navigationTitle("Telegram 验证")
            .onAppear {
                model.loadSettings()
            }
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("文漫 iOS Telegram 验证")
                .font(.system(size: 28, weight: .bold))
            Text("登录 → 检查文漫相关频道 → 检查频道链接。本阶段不做同步和消息读取。")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }

    private var errorSection: some View {
        Group {
            if let errorText = model.errorText, !errorText.isEmpty {
                Text(errorText)
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(12)
                    .background(Color.red.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
                    .accessibilityIdentifier("telegramErrorLabel")
            }
        }
    }

    private var configSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            sectionTitle("1. API 配置")
            TextField("API ID（my.telegram.org）", text: $model.apiIdText)
                .keyboardType(.numberPad)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("apiIdField")
            SecureField("API Hash", text: $model.apiHashText)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("apiHashField")
            TextField("代理（可选）：socks5://... 或 http://...", text: $model.proxyText)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("proxyField")
            Button {
                model.connect()
            } label: {
                Text(model.isBusy ? "连接中…" : "保存并连接")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.borderedProminent)
            .disabled(model.isBusy)
            .accessibilityIdentifier("connectButton")
            Text("API ID/Hash/代理保存在本机 Keychain；登录会话只保存在 App 沙盒。")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .padding(16)
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var loginSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            sectionTitle("2. 登录 Telegram")
            Picker("登录方式", selection: $loginMode) {
                Text("扫码登录").tag(0)
                Text("手机号验证码").tag(1)
            }
            .pickerStyle(.segmented)
            .accessibilityIdentifier("loginModePicker")

            if loginMode == 0 {
                qrLoginPane
            } else {
                phoneLoginPane
            }

            if model.passwordRequired {
                passwordPane
            }

            if !model.message.isEmpty {
                Text(model.message)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("loginMessageLabel")
            }
            if model.isBusy {
                ProgressView("正在请求 Telegram…")
            }
        }
        .padding(16)
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var qrLoginPane: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let qrUrl = model.qrUrl {
                QRCodeView(content: qrUrl)
                    .frame(maxWidth: .infinity)
                Text("请用另一台已登录 Telegram 的客户端扫码并确认；本机登录也可使用“手机号验证码”。")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                Text("点击下方按钮生成 Telegram 登录二维码。")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            Button {
                model.startQrLogin()
            } label: {
                Text(model.qrUrl == nil ? "开始扫码登录" : "刷新二维码")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.borderedProminent)
            .disabled(model.isBusy)
            .accessibilityIdentifier("qrStartButton")
        }
    }

    private var phoneLoginPane: some View {
        VStack(alignment: .leading, spacing: 10) {
            TextField("手机号（含国家区号，例如 +8613800000000）", text: $model.phoneText)
                .keyboardType(.default)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("phoneField")
            Button {
                model.sendPhoneCode()
            } label: {
                Text("发送验证码")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.bordered)
            .disabled(model.isBusy)
            .accessibilityIdentifier("sendCodeButton")

            TextField("验证码", text: $model.codeText)
                .keyboardType(.numberPad)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("codeField")
            Button {
                model.submitPhoneCode()
            } label: {
                Text("提交验证码")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.borderedProminent)
            .disabled(model.isBusy)
            .accessibilityIdentifier("codeSubmitButton")
        }
    }

    private var passwordPane: some View {
        VStack(alignment: .leading, spacing: 10) {
            Divider()
            sectionTitle("两步验证（2FA）")
            if let hint = model.passwordHint, !hint.isEmpty {
                Text("密码提示：\(hint)")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            SecureField("两步验证密码", text: $model.passwordText)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("passwordField")
            Button {
                model.submitPassword()
            } label: {
                Text("提交两步验证密码")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.borderedProminent)
            .disabled(model.isBusy)
            .accessibilityIdentifier("passwordSubmitButton")
        }
    }

    private var accountSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            sectionTitle("已登录 Telegram")
            Text("账号：\(model.userName ?? "未知")")
                .font(.title3.bold())
                .accessibilityIdentifier("accountLabel")
            if let username = model.userUsername, !username.isEmpty {
                Text("@\(username)")
                    .font(.subheadline.monospaced())
                    .foregroundStyle(.secondary)
            }
            if let userId = model.userId {
                Text("用户 ID：\(userId)")
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
            }
            HStack {
                Button("刷新登录状态") {
                    model.refreshStatus()
                }
                .buttonStyle(.bordered)
                .disabled(model.isBusy)
                .accessibilityIdentifier("refreshStatusButton")

                Button("退出登录") {
                    model.logout()
                }
                .buttonStyle(.bordered)
                .tint(.red)
                .disabled(model.isBusy)
                .accessibilityIdentifier("logoutButton")
            }
        }
        .padding(16)
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var channelSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            sectionTitle("3. 频道检查")
            Text("只读取会话标题、ID 和用户名，不读取消息、不下载媒体、不自动加入频道。")
                .font(.footnote)
                .foregroundStyle(.secondary)
            Button {
                model.checkManagedChannels()
            } label: {
                Text("检查文漫相关频道")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.borderedProminent)
            .disabled(model.isBusy)
            .accessibilityIdentifier("checkManagedButton")

            if !model.managedChannels.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(model.managedChannels) { channel in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(channel.title)
                                .font(.subheadline.bold())
                            Text(channel.found ? "找到" : "未找到")
                                .font(.caption)
                                .foregroundStyle(channel.found ? Color.green : Color.orange)
                            if let link = channel.link, !link.isEmpty {
                                Text(link)
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .padding(10)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
            }

            Divider()
            Text("检查自定义频道链接（支持 t.me/<username>、@username、t.me/c/<id>；多个可用逗号或换行分隔）")
                .font(.footnote)
                .foregroundStyle(.secondary)
            TextField("https://t.me/... 或 t.me/c/...", text: $model.linkText)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("channelLinkField")
            Button {
                model.checkLinks()
            } label: {
                Text("检查链接")
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 6)
            }
            .buttonStyle(.bordered)
            .disabled(model.isBusy)
            .accessibilityIdentifier("checkLinkButton")

            if !model.channelMessage.isEmpty {
                Text(model.channelMessage)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("channelMessageLabel")
            }

            if !model.channels.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(model.channels) { channel in
                        VStack(alignment: .leading, spacing: 3) {
                            Text(channel.title ?? channel.input)
                                .font(.subheadline.bold())
                            Text(channelStatusText(channel))
                                .font(.caption)
                                .foregroundStyle(channel.accessible ? Color.green : Color.orange)
                            if let link = channel.link, !link.isEmpty {
                                Text(link)
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            Text(channel.message)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                    }
                }
            }
        }
        .padding(16)
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 4) {
            Divider()
            Text("Rust \(WenmanEngine.version) · Phase 0B-2")
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
            Text("Telegram 登录与频道检查；同步、消息读取和播放器尚未实现。")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private func sectionTitle(_ text: String) -> some View {
        Text(text)
            .font(.headline)
    }

    private func channelStatusText(_ channel: TelegramChannelCheck) -> String {
        let typeText: String
        switch channel.kind {
        case "channel":
            typeText = "广播频道"
        case "group":
            typeText = "群组"
        case "user":
            typeText = "用户"
        case "invite":
            typeText = "邀请链接"
        default:
            typeText = channel.kind
        }
        let stateText = channel.accessible ? "可访问" : "不可用于同步"
        return "\(typeText) · \(stateText)"
    }
}

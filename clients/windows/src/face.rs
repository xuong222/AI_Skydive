//! The menu-bar popover from the macOS app: same width, same words, same order.
//!
//! Painting lives in the window. This module only decides where each piece
//! sits and which piece a click hits, in 96 dpi pixels.

use freefall_client_core::protocol::Mode;

pub const WIDTH: i32 = 360;
const PAD: i32 = 14;
const INNER: i32 = WIDTH - PAD * 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Px {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Px {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// Light is the day values in `Theme.Palette`. Dark is the night values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub canopy: u32,
    pub canopy_hi: u32,
    pub canopy_deep: u32,
    pub hold: u32,
    pub cutaway: u32,
    pub landed: u32,
    pub ink: u32,
    pub ink2: u32,
    pub ink3: u32,
    pub hairline: u32,
    pub hairline_strong: u32,
    pub surface: u32,
    pub sunken: u32,
}

fn blend(fg: u32, bg: u32, amount: f32) -> u32 {
    let mix = |f: u32, b: u32| (f as f32 * amount + b as f32 * (1.0 - amount)).round() as u32;
    let r = mix((fg >> 16) & 0xff, (bg >> 16) & 0xff);
    let g = mix((fg >> 8) & 0xff, (bg >> 8) & 0xff);
    let b = mix(fg & 0xff, bg & 0xff);
    (r << 16) | (g << 8) | b
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        let surface = 0x1D1F26;
        let ink = 0xF3F4F7;
        Palette {
            canopy: 0xFF7246,
            canopy_hi: 0xFF9C73,
            canopy_deep: 0xF0582B,
            hold: 0xFFBB2E,
            cutaway: 0xFF5577,
            landed: 0x38C98B,
            ink,
            ink2: 0xA4A9B5,
            ink3: 0x6D7380,
            hairline: blend(0xFFFFFF, surface, 0.09),
            hairline_strong: blend(0xFFFFFF, surface, 0.16),
            surface,
            sunken: 0x15171C,
        }
    } else {
        let surface = 0xFFFFFF;
        let ink = 0x15171C;
        Palette {
            canopy: 0xFF6233,
            canopy_hi: 0xFF8F61,
            canopy_deep: 0xE34A1C,
            hold: 0xF2A600,
            cutaway: 0xE3365A,
            landed: 0x1FA971,
            ink,
            ink2: 0x5A606C,
            ink3: 0x8C919C,
            hairline: blend(ink, surface, 0.10),
            hairline_strong: blend(ink, surface, 0.16),
            surface,
            sunken: 0xF2F3F5,
        }
    }
}

/// Window language. English matches the macOS app. Chinese is the same screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Lang {
    #[default]
    En,
    Zh,
}

fn text(lang: Lang, en: &'static str, zh: &'static str) -> &'static str {
    if lang == Lang::Zh { zh } else { en }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Off,
    Connecting,
    Ready,
    Unreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Popover,
    History,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFace {
    pub title: String,
    pub state: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snap {
    pub link: Link,
    pub problem: String,
    pub caption: String,
    pub phase: String,
    pub live: bool,
    pub listening: bool,
    pub mode: Mode,
    pub private_app: Option<String>,
    pub tasks: Vec<TaskFace>,
    pub blocks: Vec<String>,
    /// Headless `clock.report` lines. Kept for the session. The popover does
    /// not list them: the macOS window never prints that debug line.
    pub clocks: Vec<String>,
    pub page: Page,
    pub lang: Lang,
}

impl Default for Snap {
    fn default() -> Self {
        Self {
            link: Link::Connecting,
            problem: "Starting the brain.".into(),
            caption: String::new(),
            phase: String::new(),
            live: false,
            listening: false,
            mode: Mode::DryRun,
            private_app: None,
            tasks: Vec::new(),
            blocks: Vec::new(),
            clocks: Vec::new(),
            page: Page::Popover,
            lang: Lang::En,
        }
    }
}

fn is_activity(phase: &str) -> bool {
    matches!(phase, "Thinking" | "Working" | "Paused" | "Waiting for you")
}

/// A brain error the header can show. A step detail ("click Save") is not one.
pub fn is_error_phase(phase: &str) -> bool {
    phase.starts_with("Cannot transcribe")
        || phase.starts_with("Error")
        || phase == "Task failed"
        || phase == "Task ended without verification"
        || phase == "Task exceeded its time limit"
        || phase == "Invalid event or busy session"
        || phase.contains("did not run")
        || phase.starts_with("No screen frame")
        || phase.starts_with("no screen frame")
        || phase.starts_with("The Demo model is scripted")
}

/// Header phase after the macOS rule.
///
/// Listening only while the mic is open or Live is on (`mic_open`). A
/// transcribe error is the same: it is not the idle header once Talk is up.
/// Any other error, and a working detail, stay only while a task is active.
fn visible_phase<'a>(phase: &'a str, mic_open: bool, busy: bool) -> &'a str {
    if phase.is_empty() {
        return "";
    }
    if phase == "Listening" {
        return if mic_open { phase } else { "" };
    }
    if phase.starts_with("Cannot transcribe") {
        return if mic_open { phase } else { "" };
    }
    if is_activity(phase) {
        return phase;
    }
    if busy { phase } else { "" }
}

/// What to store when a phase line arrives.
///
/// Activity labels are kept so the header can show them. An error or a step
/// detail that is already over is dropped, so it cannot come back as the
/// header when the next task starts.
pub fn stored_phase(text: &str, mic_open: bool, busy: bool) -> String {
    if text.is_empty() || text == "Listening" || is_activity(text) {
        return text.to_string();
    }
    if visible_phase(text, mic_open, busy).is_empty() { String::new() } else { text.to_string() }
}

/// Task list changed. A finished task takes its error and its step detail with it.
/// Listening and the activity labels stay; the next label replaces those.
pub fn phase_after_tasks(phase: &str, busy: bool) -> String {
    if busy || phase.is_empty() || phase == "Listening" || is_activity(phase) {
        phase.to_string()
    } else {
        String::new()
    }
}

/// Header word. Ready is green; a current phase from the brain replaces it.
pub fn status_text(link: Link, phase: &str, lang: Lang, mic_open: bool, busy: bool) -> String {
    let phase = visible_phase(phase, mic_open, busy);
    match link {
        Link::Off => text(lang, "Not connected", "未连接").into(),
        Link::Connecting => text(lang, "Connecting", "正在连接").into(),
        Link::Unreachable => text(lang, "Not reachable", "连不上").into(),
        Link::Ready if phase.is_empty() => text(lang, "Ready", "就绪").into(),
        Link::Ready => phase_label(phase, lang),
    }
}

fn phase_label(phase: &str, lang: Lang) -> String {
    if phase.starts_with("Cannot transcribe") {
        return text(lang, "Cannot transcribe", "转写不了").into();
    }
    if lang == Lang::En {
        return phase.to_string();
    }
    if phase.contains("did not run") {
        return "没执行".into();
    }
    if phase.starts_with("No screen frame") || phase.starts_with("no screen frame") {
        return "还没有画面".into();
    }
    if phase.starts_with("The Demo model is scripted") {
        return "演示模型只能预演".into();
    }
    match phase {
        "Listening" => "正在听",
        "Thinking" => "正在想",
        "Working" => "正在做",
        "Paused" => "已暂停",
        "Waiting for you" => "等你确认",
        "Task failed" => "失败了",
        "Task ended without verification" => "没核对完",
        "Task exceeded its time limit" => "超时了",
        "Invalid event or busy session" => "这会儿忙",
        other => other,
    }
    .into()
}

pub fn status_color(colors: &Palette, link: Link, phase: &str, mic_open: bool, busy: bool) -> u32 {
    let phase = visible_phase(phase, mic_open, busy);
    match link {
        Link::Ready if phase.is_empty() => colors.landed,
        Link::Ready if phase == "Paused" || phase == "Waiting for you" => colors.hold,
        Link::Ready if is_error_phase(phase) => colors.cutaway,
        Link::Ready => colors.canopy,
        Link::Connecting => colors.hold,
        Link::Unreachable => colors.cutaway,
        Link::Off => colors.ink3,
    }
}

/// The sentence under the header while connected. Same shape as
/// `Disclosure.indicator`, without a company name this window does not know.
pub fn sending_line(private_app: Option<&str>, active: bool, lang: Lang) -> String {
    match private_app.map(str::trim).filter(|name| !name.is_empty()) {
        Some(app) if active => {
            if lang == Lang::Zh { format!("只把「{app}」发给模型") } else { format!("Private: sending only {app}") }
        }
        Some(app) => {
            if lang == Lang::Zh { format!("只看「{app}」，你开口才发送") } else { format!("Private: {app} only, shared when you ask") }
        }
        None if active => text(lang, "Sending your screen, voice and app text", "正在把屏幕、语音和应用文字发给模型").into(),
        None => text(lang, "Shared when you ask: your screen, voice and app text", "你开口时才发送屏幕、语音和应用文字").into(),
    }
}

pub fn mode_title(mode: Mode, lang: Lang) -> &'static str {
    match (mode, lang) {
        (Mode::DryRun, Lang::Zh) => "预演",
        (Mode::Background, Lang::Zh) => "后台",
        (Mode::Drive, Lang::Zh) => "驱动",
        (Mode::Guide, Lang::Zh) => "讲解",
        (Mode::DryRun, Lang::En) => "Dry-run",
        (Mode::Background, Lang::En) => "Background",
        (Mode::Drive, Lang::En) => "Drive",
        (Mode::Guide, Lang::En) => "Guide",
    }
}

/// The sentence under the segments. Copied from the macOS app.
pub fn mode_note(mode: Mode, lang: Lang) -> &'static str {
    match (mode, lang) {
        (Mode::DryRun, Lang::En) => "Shows what it would do. Nothing is clicked.",
        (Mode::Background, Lang::En) => "Acts in your apps while you keep working. Your pointer stays put.",
        (Mode::Drive, Lang::En) => "Uses your real mouse and keyboard. Move to take over.",
        (Mode::Guide, Lang::En) => "Explains, points and draws. You do the clicking; it never acts.",
        (Mode::DryRun, Lang::Zh) => "只标出要做什么，不点击。",
        (Mode::Background, Lang::Zh) => "在应用里操作，你的鼠标留在原地。",
        (Mode::Drive, Lang::Zh) => "移动真鼠标并打字。你一动就接管。",
        (Mode::Guide, Lang::Zh) => "只讲解、指出位置、画标记，不会替你点击。",
    }
}

pub fn live_detail(on: bool, lang: Lang) -> &'static str {
    if on { text(lang, "Listening and watching", "正在听，也看着屏幕") } else { text(lang, "Talk while it watches and acts", "边说边看，它来操作") }
}

pub fn ask_placeholder(lang: Lang) -> &'static str {
    text(lang, "Ask Freefall to do something", "让 Freefall 做一件事")
}

/// "Hold" in the row under the ask field. The key itself is [`talk_key_name`].
pub fn talk_hold(lang: Lang) -> &'static str {
    text(lang, "Hold", "按住")
}

/// The key this window actually listens for. macOS shows ⌃Space in the same keycap.
pub fn talk_key_name(lang: Lang) -> &'static str {
    text(lang, "Right Ctrl", "右 Ctrl")
}

/// The rest of the macOS sentence: "Hold [key] to talk from any app".
pub fn talk_rest(lang: Lang) -> &'static str {
    text(lang, "to talk from any app", "在任何应用里说话")
}

/// The whole sentence under the ask field, for a place that cannot draw the keycap.
pub fn talk_hint(lang: Lang) -> &'static str {
    text(lang, "Hold Right Ctrl to talk from any app", "按住右 Ctrl，在任何应用里说话")
}

pub fn instant_hint(lang: Lang) -> &'static str {
    text(lang, "Instant: \u{201C}scroll down\u{201D}", "即时：scroll down")
}

pub fn text_live(lang: Lang) -> &'static str {
    text(lang, "Live", "实时")
}

pub fn text_now(lang: Lang) -> &'static str {
    text(lang, "Now", "正在做")
}
pub fn text_recent(lang: Lang) -> &'static str {
    text(lang, "Recent", "最近")
}
pub fn text_see_all(lang: Lang) -> &'static str {
    text(lang, "See all", "全部")
}
pub fn text_empty(lang: Lang) -> &'static str {
    text(lang, "Nothing yet. Ask for something above.", "还没有。在上面说一件事。")
}
pub fn text_history(lang: Lang) -> &'static str {
    text(lang, "History", "历史")
}
pub fn text_settings(lang: Lang) -> &'static str {
    text(lang, "Settings", "设置")
}
pub fn text_quit(lang: Lang) -> &'static str {
    text(lang, "Quit", "退出")
}
pub fn text_stop(lang: Lang) -> &'static str {
    text(lang, "Stop", "停止")
}
pub fn text_blocked(lang: Lang) -> &'static str {
    text(lang, "Blocked", "已拦住")
}
pub fn text_no_tasks(lang: Lang) -> &'static str {
    text(lang, "No tasks yet", "还没有任务")
}
pub fn text_language(lang: Lang) -> &'static str {
    text(lang, "Language", "语言")
}
pub fn text_behaviour(lang: Lang) -> &'static str {
    text(lang, "Behaviour", "行为")
}
pub fn text_shortcuts(lang: Lang) -> &'static str {
    text(lang, "Shortcuts", "快捷键")
}
pub fn text_hold_any(lang: Lang) -> &'static str {
    talk_hint(lang)
}

pub fn text_input_mode(lang: Lang) -> &'static str {
    text(lang, "Input mode", "输入模式")
}

pub fn text_models(lang: Lang) -> &'static str {
    text(lang, "Models", "模型")
}

pub fn text_push_to_talk(lang: Lang) -> &'static str {
    text(lang, "Push to talk", "按住说话")
}

pub fn text_stop_everything(lang: Lang) -> &'static str {
    text(lang, "Stop everything", "全部停止")
}

pub fn text_confirm_cancel(lang: Lang) -> &'static str {
    text(lang, "Confirm / cancel", "确认 / 取消")
}

pub fn text_esc_twice(lang: Lang) -> &'static str {
    text(lang, "Esc Esc", "Esc Esc")
}

pub fn text_return_key(lang: Lang) -> &'static str {
    text(lang, "Return", "回车")
}

pub fn text_esc_key(lang: Lang) -> &'static str {
    text(lang, "Esc", "Esc")
}

pub fn text_share(lang: Lang) -> &'static str {
    text(lang, "Share", "共享")
}

/// Settings > Privacy. The macOS section is "What leaves your Mac".
pub fn text_leaves(lang: Lang) -> &'static str {
    text(lang, "What leaves this computer", "会离开这台电脑的内容")
}

pub fn text_private_mode(lang: Lang) -> &'static str {
    text(lang, "Private mode: one app", "隐私模式：一个应用")
}
pub fn text_privacy(lang: Lang) -> &'static str {
    text(lang, "Privacy", "隐私")
}
pub fn text_whole_screen(lang: Lang) -> &'static str {
    text(lang, "Whole screen", "整个屏幕")
}
pub fn text_choose(lang: Lang, app: Option<&str>) -> String {
    match app.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) if lang == Lang::Zh => format!("仅「{name}」"),
        Some(name) => format!("Private: {name}"),
        None => text_private_mode(lang).into(),
    }
}
pub fn text_now_button(lang: Lang) -> &'static str {
    text(lang, "Now", "现在")
}
pub fn text_cancel(lang: Lang) -> &'static str {
    text(lang, "Cancel", "取消")
}
pub fn text_bind(lang: Lang) -> &'static str {
    text(lang, "Bind", "绑定")
}
pub fn text_bind_label(lang: Lang) -> &'static str {
    text(lang, "App name or pid", "应用名或进程号")
}
pub fn text_private(lang: Lang) -> &'static str {
    text(lang, "Private", "指定应用")
}
pub fn text_type_app(lang: Lang) -> &'static str {
    text(lang, "Type an app name or a pid", "输入应用名或进程号")
}
pub fn text_model(lang: Lang) -> &'static str {
    text(lang, "Provider and model", "提供方和模型")
}
pub fn text_key(lang: Lang) -> &'static str {
    text(lang, "Paste the key", "粘贴钥匙")
}
pub fn text_save(lang: Lang) -> &'static str {
    text(lang, "Save", "保存")
}
/// Shown under Save, and as the popover line when the model text has no provider.
/// The example stays first: that line is also the validation message.
/// The rest is the macOS key sentence, without calling this computer a Mac or a Keychain.
pub fn text_model_hint(lang: Lang) -> &'static str {
    text(
        lang,
        "Example: deepseek:deepseek-flash. Freefall hands the key only to the brain it starts on this computer, as that process's environment: never over the network, never to files or logs.",
        "例如 deepseek:deepseek-flash。Freefall 只把钥匙交给这台电脑上启动的大脑，作为那个进程的环境：不经过网络，不写入文件或日志。",
    )
}

pub fn disclosure(lang: Lang) -> &'static str {
    text(
        lang,
        "Freefall sends your screen, your voice and the text of the app you are using to the model you picked, while it is running.",
        "运行时，Freefall 会把你的屏幕、你的语音，以及当前应用里的文字，发给你选的模型。",
    )
}

pub fn drive_warning(lang: Lang) -> &'static str {
    text(lang, "Drive mode moves your pointer and types on this computer. Esc twice stops it.", "驱动模式会移动鼠标并打字。一秒内按两次 Esc 停止。")
}

pub fn shown_problem(lang: Lang, problem: &str) -> String {
    localize(lang, problem)
}

/// Banner text for a caption. Same words as [`shown_problem`], plus the
/// transcript prefix the window itself adds.
pub fn shown_caption(lang: Lang, caption: &str) -> String {
    localize(lang, caption)
}

/// Chinese banner for a transcribe failure. The short form stays "转写不了".
/// A reason after it keeps the speech service and the cause.
fn transcribe_caption_zh(text: &str) -> String {
    let detail = text
        .strip_prefix("Cannot transcribe")
        .unwrap_or("")
        .trim_start_matches([':', ' ', '.']);
    if detail.is_empty() || detail == "or start task" {
        return "转写不了".into();
    }
    let mut spoken = detail.to_string();
    for (en, zh) in [
        ("DeepSeek speech", "DeepSeek 语音"),
        ("OpenAI speech", "OpenAI 语音"),
        ("Gemini speech", "Gemini 语音"),
        ("Groq speech", "Groq 语音"),
        ("no DEEPSEEK_API_KEY", "没有 DEEPSEEK_API_KEY"),
        ("no OPENAI_API_KEY", "没有 OPENAI_API_KEY"),
        ("no GEMINI_API_KEY", "没有 GEMINI_API_KEY"),
        ("no GOOGLE_API_KEY", "没有 GOOGLE_API_KEY"),
        ("audio is longer than 120 seconds", "声音超过 120 秒"),
        ("no speech-to-text key", "没有可用的语音钥匙"),
        ("the response was not JSON", "返回的不是 JSON"),
        ("audio has no sample rate", "没有采样率"),
        ("no API key for STT ", "这项语音没有钥匙："),
        (" (set ", "（请设置 "),
    ] {
        spoken = spoken.replace(en, zh);
    }
    format!("转写不了。{}", spoken)
}

fn localize(lang: Lang, text: &str) -> String {
    if lang == Lang::En {
        return text.to_string();
    }
    if let Some(rest) = text.strip_prefix("You: ") {
        return format!("你：{rest}");
    }
    match text {
        "Starting the brain." => return "正在启动大脑。".into(),
        "The brain is not connected. That was not sent." => return "还没连上大脑，这句话没送出去。".into(),
        "The brain disconnected. This window will try again." => return "大脑断开了，窗口会再连。".into(),
        "Connected." => return "已连接。".into(),
        _ => {}
    }
    if text.starts_with("Cannot transcribe") {
        return transcribe_caption_zh(text);
    }
    if text.contains("GEMINI_API_KEY") || text.contains("no Gemini API key") {
        return "实时对话需要 Gemini 的钥匙，现在这把开不了。".into();
    }
    if text == "cannot start the live session" {
        return "实时对话开不了。".into();
    }
    if text.starts_with("no frame") {
        return "没有画面".into();
    }
    if text.starts_with("microphone") {
        return "麦克风没开".into();
    }
    if text.starts_with("voice:") || text.starts_with("speech:") {
        return "说不了".into();
    }
    if text.starts_with("Could not start the brain") {
        return "大脑启动不了。".into();
    }
    if text.starts_with("The brain did not start") {
        return "大脑没启动。日志在 %LOCALAPPDATA%\\Freefall\\brain.log。".into();
    }
    if text.starts_with("The brain is not installed") {
        return "大脑没装在这个程序旁边。".into();
    }
    if text.starts_with("drive mode needs") {
        return "驱动模式需要 Esc 和接管钩子。".into();
    }
    if text.contains("nothing is captured") {
        return "这个应用没有窗口，所以没有画面。".into();
    }
    if text.starts_with("The Demo model is scripted") {
        return "演示模型只能预演。".into();
    }
    text.to_string()
}

/// Link, the problem line, and the caption. One status sentence updates all three.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub link: Link,
    pub problem: String,
    pub caption: String,
}

fn device_status(text: &str) -> bool {
    text.starts_with("no frame") || text.starts_with("microphone") || text.starts_with("voice:") || text.starts_with("speech:")
}

/// A live-session failure is not a dead brain. The session is still connected.
fn live_side_error(text: &str) -> bool {
    text == "cannot start the live session" || text == "live session closed"
}

/// Apply one status sentence.
///
/// `Connected` and `Starting` are the brain link. A missing frame, the
/// microphone, and voice playback are captions on the current link. `frame ok`
/// drops a frame caption once a later frame worked. A brain error is a phase
/// line and is ignored here. Anything else is the brain being unreachable.
pub fn apply_connection(state: &mut Connection, text: &str) {
    if text.starts_with("Connected") {
        state.link = Link::Ready;
        state.problem.clear();
        if device_status(&state.caption) {
            state.caption.clear();
        }
    } else if text.starts_with("Starting") {
        state.link = Link::Connecting;
        state.problem = text.to_string();
    } else if text == "frame ok" {
        if state.caption.starts_with("no frame") {
            state.caption.clear();
        }
    } else if device_status(text) {
        state.caption = text.to_string();
    } else if live_side_error(text) {
        // Leave the link alone. Live already turned off.
    } else if is_error_phase(text) {
        // "Task ended without verification" and the other brain errors are a
        // phase. They must not turn the header into Not reachable.
    } else {
        state.link = Link::Unreachable;
        state.problem = text.to_string();
    }
}

/// Speech recovered. A playback or voice caption is over; a transcript stays.
pub fn drop_spent_caption(caption: &mut String) -> bool {
    if caption.starts_with("speech:") || caption.starts_with("voice:") {
        caption.clear();
        true
    } else {
        false
    }
}

/// The reason, without the `blocked:` prefix the log stores.
pub fn block_reason(block: &str) -> &str {
    block.trim_start_matches("blocked:").trim()
}

pub fn confirm_title(lang: Lang, summary: &str, seconds: f64) -> String {
    if lang == Lang::Zh { format!("{summary}（{seconds:.0} 秒）") } else { format!("{summary} ({seconds:.0}s)") }
}

const MODES: [Mode; 4] = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];

fn mode_track(x: i32, y: i32, w: i32) -> (Px, [Px; 4]) {
    let track = Px::new(x, y, w, 28);
    let inner = w - 4;
    let seg = inner / 4;
    let modes = [0, 1, 2, 3].map(|i| {
        let width = if i == 3 { inner - 3 * seg } else { seg };
        Px::new(x + 2 + i * seg, y + 2, width, 24)
    });
    (track, modes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Popover {
    pub width: i32,
    pub height: i32,
    pub header: Px,
    pub mark: Px,
    pub status_dot: Px,
    pub status: Px,
    pub gear: Px,
    pub problem: Option<Px>,
    pub sending: Option<Px>,
    pub field: Px,
    pub mic: Px,
    pub edit: Px,
    pub talk_hold: Px,
    pub talk_key: Px,
    pub talk_rest: Px,
    pub instant: Px,
    pub live: Px,
    pub toggle: Px,
    pub track: Px,
    pub modes: [Px; 4],
    pub note: Px,
    pub now_rule: Option<Px>,
    pub now_label: Option<Px>,
    pub now: Option<Px>,
    pub now_title: Option<Px>,
    pub stop: Option<Px>,
    pub steps: Vec<Px>,
    pub recent_rule: Px,
    pub recent_label: Px,
    pub see_all: Px,
    pub recent: Vec<Px>,
    pub empty_recent: Option<Px>,
    pub footer_rule: Px,
    pub history: Px,
    pub settings: Px,
    pub zh: Px,
    pub en: Px,
    pub quit: Px,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sheet {
    pub width: i32,
    pub height: i32,
    pub back: Px,
    pub rows: Vec<Px>,
    pub track: Px,
    pub modes: [Px; 4],
    pub screen: Px,
    pub choose: Px,
    pub zh: Px,
    pub en: Px,
    pub model: Px,
    pub key: Px,
    pub save: Px,
    pub mode_note: Px,
    pub hint: Px,
    pub shortcuts: Px,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Popover(Popover),
    History(Sheet),
    Settings(Sheet),
}

pub fn active_task(tasks: &[TaskFace]) -> Option<&TaskFace> {
    tasks.iter().rev().find(|task| task.state == "active")
}

pub fn recent_tasks(tasks: &[TaskFace]) -> Vec<&TaskFace> {
    tasks.iter().rev().filter(|task| task.state != "active").take(4).collect()
}

/// Stopped is not a clean finish. The recent row and history use the warning colour.
pub fn task_warning(state: &str) -> bool {
    matches!(state, "stopped" | "failed" | "error")
}

fn latest_note(notes: &[String]) -> Option<&str> {
    notes.iter().rev().map(|note| note.trim()).find(|note| !note.is_empty())
}

/// Title, plus the latest note when the task has one. The row ellipsizes.
pub fn task_row_text(task: &TaskFace) -> String {
    match latest_note(&task.notes) {
        Some(note) => format!("{} \u{2014} {note}", task.title),
        None => task.title.clone(),
    }
}

/// Approximate Segoe UI width at `size` pixels. The status uses it so a short
/// word sits next to the gear, the way the macOS header does.
fn text_px(s: &str, size: i32) -> i32 {
    let mut w = 0i32;
    for ch in s.chars() {
        let u = ch as u32;
        w += if u >= 0x2E80 {
            size
        } else if ch == ' ' {
            size * 30 / 100
        } else if matches!(ch, 'i' | 'l' | 'I' | 'j' | 't' | 'f' | 'r' | '.' | ',' | ':' | '\'' | '"') {
            size * 35 / 100
        } else if ch.is_ascii_uppercase() {
            size * 70 / 100
        } else {
            size * 55 / 100
        };
    }
    w + 10
}

fn active(snap: &Snap) -> bool {
    if snap.live || snap.listening {
        return true;
    }
    // Listening is the brain's idle label. It is not "in use" unless the mic is open.
    // A stale error or a step detail from a finished task is not "in use" either.
    let busy = active_task(&snap.tasks).is_some();
    let phase = visible_phase(&snap.phase, false, busy);
    if phase.is_empty() || phase == "Paused" || is_error_phase(phase) {
        return false;
    }
    matches!(phase, "Thinking" | "Working" | "Waiting for you") || busy
}

/// What the line under the header shows.
pub fn banner(snap: &Snap) -> String {
    if !snap.caption.is_empty() {
        return shown_caption(snap.lang, &snap.caption);
    }
    if snap.link != Link::Ready {
        if snap.problem.is_empty() {
            status_text(snap.link, "", snap.lang, snap.listening || snap.live, false)
        } else {
            shown_problem(snap.lang, &snap.problem)
        }
    } else {
        sending_line(snap.private_app.as_deref(), active(snap), snap.lang)
    }
}

pub fn layout(snap: &Snap) -> Frame {
    match snap.page {
        Page::Popover => Frame::Popover(popover(snap)),
        Page::History => Frame::History(history(snap)),
        Page::Settings => Frame::Settings(settings(snap)),
    }
}

fn popover(snap: &Snap) -> Popover {
    // Same stack as PopoverView: header, brain or sending line, ask field,
    // "Hold [key] to talk from any app" plus the instant example, Live, the
    // four modes, the current task, Recent, then History / Settings / Quit.
    let mut y = 12;
    let header = Px::new(0, y, WIDTH, 28);
    let mark = Px::new(PAD, y + 6, 16, 16);
    let gear = Px::new(WIDTH - PAD - 24, y + 2, 24, 24);
    let mic_open = snap.listening || snap.live;
    let busy = active_task(&snap.tasks).is_some();
    let word = status_text(snap.link, &snap.phase, snap.lang, mic_open, busy);
    let status_w = text_px(&word, 11).clamp(24, gear.x - 8 - 130);
    let status = Px::new(gear.x - 8 - status_w, y, status_w, header.h);
    let status_dot = Px::new(status.x - 12, y + 11, 6, 6);
    y += 28 + 10;
    let connected = snap.link == Link::Ready && snap.caption.is_empty();
    let (problem, sending) = if connected {
        let row = Px::new(PAD, y, INNER, 32);
        y += 32 + 10;
        (None, Some(row))
    } else {
        let row = Px::new(PAD, y, INNER, 36);
        y += 36 + 10;
        (Some(row), None)
    };
    let field = Px::new(PAD, y, INNER, 40);
    let mic = Px::new(PAD + 6, y + 6, 28, 28);
    let edit = Px::new(PAD + 40, y + 8, INNER - 52, 24);
    y += 40 + 6;
    // Widths measured for Segoe UI 11px: Hold, the Right Ctrl keycap,
    // "to talk from any app", and Instant: “scroll down”, with 4px gaps.
    let talk_hold = Px::new(PAD, y, 32, 20);
    let talk_key = Px::new(50, y, 64, 20);
    let talk_rest = Px::new(118, y, 110, 20);
    let instant = Px::new(232, y, 114, 20);
    y += 20 + 10;
    let live = Px::new(PAD, y, INNER, 36);
    let toggle = Px::new(WIDTH - PAD - 36, y + 8, 36, 20);
    y += 36 + 7;
    let (track, modes) = mode_track(PAD, y, INNER);
    y += 28 + 7;
    let note = Px::new(PAD, y, INNER, 36);
    y += 36 + 12;
    let current = active_task(&snap.tasks);
    let step_n = current.map(|task| task.notes.len().min(6)).unwrap_or(0);
    // Old block lines are history. They do not keep a Now card or a Stop
    // button up after the task that hit them has ended.
    let block_n = if current.is_some() { snap.blocks.len().min(3) } else { 0 };
    let (now_rule, now_label, now, now_title, stop, steps) = if current.is_none() {
        (None, None, None, None, None, Vec::new())
    } else {
        let rule = Px::new(0, y, WIDTH, 1);
        y += 1 + 12;
        let label = Px::new(PAD, y, 120, 16);
        y += 16 + 8;
        let body = (step_n + block_n) as i32 * 24;
        let card_h = 8 + 22 + 8 + body + 10;
        let card = Px::new(PAD, y, INNER, card_h);
        let stop = Px::new(card.x + card.w - 10 - 64, card.y + 8, 64, 22);
        let title = Px::new(card.x + 10, card.y + 8, stop.x - card.x - 18, 22);
        let mut steps = Vec::new();
        let step_y = card.y + 38;
        for i in 0..(step_n + block_n) {
            steps.push(Px::new(card.x + 10, step_y + i as i32 * 24, card.w - 20, 24));
        }
        y += card_h + 12;
        (Some(rule), Some(label), Some(card), Some(title), Some(stop), steps)
    };
    let recent_rule = Px::new(0, y, WIDTH, 1);
    y += 1 + 12;
    let recent_label = Px::new(PAD, y, INNER - 64, 16);
    let see_all = Px::new(WIDTH - PAD - 56, y, 56, 16);
    y += 16 + 6;
    let finished = recent_tasks(&snap.tasks);
    let (recent, empty_recent) = if finished.is_empty() {
        let row = Px::new(PAD, y, INNER, 26);
        y += 26;
        (Vec::new(), Some(row))
    } else {
        let mut rows = Vec::new();
        for _ in &finished {
            rows.push(Px::new(PAD, y, INNER, 26));
            y += 26;
        }
        (rows, None)
    };
    y += 12;
    let footer_rule = Px::new(0, y, WIDTH, 1);
    y += 1 + 9;
    let footer_y = y;
    let history = Px::new(PAD, footer_y, 58, 18);
    let settings = Px::new(PAD + 72, footer_y, 64, 18);
    // The language switch stays, on this footer row, so it does not insert a
    // band between Recent and History the macOS popover does not have.
    let zh = Px::new(196, footer_y - 2, 44, 22);
    let en = Px::new(246, footer_y - 2, 58, 22);
    let quit = Px::new(WIDTH - PAD - 36, footer_y, 36, 18);
    y += 18 + 9;
    Popover {
        width: WIDTH,
        height: y,
        header,
        mark,
        status_dot,
        status,
        gear,
        problem,
        sending,
        field,
        mic,
        edit,
        talk_hold,
        talk_key,
        talk_rest,
        instant,
        live,
        toggle,
        track,
        modes,
        note,
        now_rule,
        now_label,
        now,
        now_title,
        stop,
        steps,
        recent_rule,
        recent_label,
        see_all,
        recent,
        empty_recent,
        footer_rule,
        history,
        settings,
        zh,
        en,
        quit,
    }
}

fn history(snap: &Snap) -> Sheet {
    let mut y = 48;
    let mut rows = Vec::new();
    let n = snap.tasks.len().min(12) + snap.blocks.len().min(4);
    let count = n.max(1);
    for _ in 0..count {
        rows.push(Px::new(PAD, y, INNER, 34));
        y += 34;
    }
    y += 16;
    Sheet {
        width: WIDTH,
        height: y,
        back: Px::new(PAD, 14, 80, 22),
        rows,
        track: Px::new(0, 0, 0, 0),
        modes: [Px::new(0, 0, 0, 0); 4],
        screen: Px::new(0, 0, 0, 0),
        choose: Px::new(0, 0, 0, 0),
        zh: Px::new(0, 0, 0, 0),
        en: Px::new(0, 0, 0, 0),
        model: Px::new(0, 0, 0, 0),
        key: Px::new(0, 0, 0, 0),
        save: Px::new(0, 0, 0, 0),
        mode_note: Px::new(0, 0, 0, 0),
        hint: Px::new(0, 0, 0, 0),
        shortcuts: Px::new(0, 0, 0, 0),
    }
}

/// Settings, in the macOS pane order this window can operate:
/// Behaviour (input mode), Models (provider and key), Shortcuts, Privacy,
/// then the language switch. One column, because the window is the 360-wide popover.
fn settings(_snap: &Snap) -> Sheet {
    let mut y = 72;
    // "Behaviour" at track.y - 38, "Input mode" at track.y - 20.
    let (track, modes) = mode_track(PAD, y + 38, INNER);
    let mode_note = Px::new(PAD, track.y + track.h + 4, INNER, 36);
    y = mode_note.y + mode_note.h + 14;
    // "Models" at model.y - 38, "Provider and model" at model.y - 20.
    let model = Px::new(PAD, y + 38, INNER, 24);
    let key = Px::new(PAD, model.y + model.h + 24, INNER, 24);
    let save = Px::new(PAD, key.y + key.h + 6, 72, 28);
    let hint = Px::new(PAD, save.y + save.h + 6, INNER, 48);
    y = hint.y + hint.h + 14;
    // "Shortcuts" at shortcuts.y - 20. Three key rows inside.
    let shortcuts = Px::new(PAD, y + 20, INNER, 72);
    y = shortcuts.y + shortcuts.h + 14;
    // "Privacy" at screen.y - 40, "What leaves this computer" at screen.y - 20.
    let screen = Px::new(PAD, y + 40, 148, 28);
    let choose = Px::new(screen.x + screen.w + 8, screen.y, INNER - screen.w - 8, 28);
    y = screen.y + screen.h + 6 + 32 + 14;
    let zh = Px::new(PAD, y + 20, 100, 28);
    let en = Px::new(PAD + 108, zh.y, 108, 28);
    Sheet {
        width: WIDTH,
        height: zh.y + zh.h + 18,
        back: Px::new(PAD, 14, 88, 22),
        rows: Vec::new(),
        track,
        modes,
        screen,
        choose,
        zh,
        en,
        model,
        key,
        save,
        mode_note,
        hint,
        shortcuts,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Drag,
    Gear,
    Mic,
    Field,
    Live,
    Mode(Mode),
    Stop,
    History,
    SeeAll,
    Settings,
    Quit,
    Back,
    Screen,
    ChooseApp,
    Lang(Lang),
    SaveModel,
    None,
}

pub fn hit(frame: &Frame, x: i32, y: i32) -> Hit {
    match frame {
        Frame::Popover(view) => hit_popover(view, x, y),
        Frame::History(view) => {
            if view.back.contains(x, y) {
                Hit::Back
            } else {
                Hit::None
            }
        }
        Frame::Settings(view) => {
            if view.back.contains(x, y) {
                return Hit::Back;
            }
            for (i, rect) in view.modes.iter().enumerate() {
                if rect.contains(x, y) {
                    return Hit::Mode(MODES[i]);
                }
            }
            if view.screen.contains(x, y) {
                return Hit::Screen;
            }
            if view.choose.contains(x, y) {
                return Hit::ChooseApp;
            }
            if view.zh.contains(x, y) {
                return Hit::Lang(Lang::Zh);
            }
            if view.en.contains(x, y) {
                return Hit::Lang(Lang::En);
            }
            if view.save.contains(x, y) {
                return Hit::SaveModel;
            }
            Hit::None
        }
    }
}

fn hit_popover(view: &Popover, x: i32, y: i32) -> Hit {
    if view.gear.contains(x, y) {
        return Hit::Gear;
    }
    if view.header.contains(x, y) {
        return Hit::Drag;
    }
    if view.mic.contains(x, y) {
        return Hit::Mic;
    }
    if view.field.contains(x, y) {
        return Hit::Field;
    }
    if view.toggle.contains(x, y) {
        return Hit::Live;
    }
    for (i, rect) in view.modes.iter().enumerate() {
        if rect.contains(x, y) {
            return Hit::Mode(MODES[i]);
        }
    }
    if view.stop.is_some_and(|rect| rect.contains(x, y)) {
        return Hit::Stop;
    }
    if view.see_all.contains(x, y) {
        return Hit::SeeAll;
    }
    if view.history.contains(x, y) {
        return Hit::History;
    }
    if view.settings.contains(x, y) {
        return Hit::Settings;
    }
    if view.quit.contains(x, y) {
        return Hit::Quit;
    }
    if view.zh.contains(x, y) {
        return Hit::Lang(Lang::Zh);
    }
    if view.en.contains(x, y) {
        return Hit::Lang(Lang::En);
    }
    Hit::None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pop(snap: &Snap) -> Popover {
        match layout(snap) {
            Frame::Popover(view) => view,
            _ => panic!("popover"),
        }
    }

    #[test]
    fn the_popover_is_the_menu_bar_width() {
        let view = pop(&Snap::default());
        assert_eq!(view.width, 360);
        assert!(view.mic.contains(view.mic.x + 4, view.mic.y + 4));
        assert!(view.field.contains(view.mic.x, view.mic.y));
        assert!(view.edit.x > view.mic.x);
    }

    #[test]
    fn modes_run_dry_run_background_drive_guide() {
        let view = pop(&Snap::default());
        let mid = |rect: Px| (rect.x + rect.w / 2, rect.y + rect.h / 2);
        let frame = Frame::Popover(view.clone());
        assert_eq!(hit(&frame, mid(view.modes[0]).0, mid(view.modes[0]).1), Hit::Mode(Mode::DryRun));
        assert_eq!(hit(&frame, mid(view.modes[1]).0, mid(view.modes[1]).1), Hit::Mode(Mode::Background));
        assert_eq!(hit(&frame, mid(view.modes[2]).0, mid(view.modes[2]).1), Hit::Mode(Mode::Drive));
        assert_eq!(hit(&frame, mid(view.modes[3]).0, mid(view.modes[3]).1), Hit::Mode(Mode::Guide));
        assert!(view.modes[0].x < view.modes[1].x);
    }

    #[test]
    fn the_notes_are_the_macos_notes() {
        assert_eq!(mode_note(Mode::DryRun, Lang::En), "Shows what it would do. Nothing is clicked.");
        assert_eq!(mode_note(Mode::Background, Lang::En), "Acts in your apps while you keep working. Your pointer stays put.");
        assert_eq!(mode_note(Mode::Drive, Lang::En), "Uses your real mouse and keyboard. Move to take over.");
        assert_eq!(mode_note(Mode::Guide, Lang::En), "Explains, points and draws. You do the clicking; it never acts.");
        assert_eq!(mode_title(Mode::DryRun, Lang::En), "Dry-run");
        assert_eq!(mode_note(Mode::DryRun, Lang::Zh), "只标出要做什么，不点击。");
        assert_eq!(status_text(Link::Ready, "", Lang::Zh, false, false), "就绪");
    }

    #[test]
    fn the_header_uses_the_macos_words() {
        assert_eq!(status_text(Link::Off, "", Lang::En, false, false), "Not connected");
        assert_eq!(status_text(Link::Connecting, "", Lang::En, false, false), "Connecting");
        assert_eq!(status_text(Link::Unreachable, "", Lang::En, false, false), "Not reachable");
        assert_eq!(status_text(Link::Ready, "", Lang::En, false, false), "Ready");
        assert_eq!(status_text(Link::Ready, "Listening", Lang::En, true, false), "Listening");
        assert_eq!(status_text(Link::Ready, "Listening", Lang::Zh, false, false), "就绪");
        assert_eq!(status_text(Link::Ready, "Cannot transcribe or start task", Lang::Zh, true, false), "转写不了");
    }

    #[test]
    fn an_idle_header_is_ready_once_talk_and_the_task_are_over() {
        let colors = palette(false);
        assert_eq!(status_text(Link::Ready, "Listening", Lang::Zh, false, false), "就绪");
        assert_eq!(status_text(Link::Ready, "Listening", Lang::En, false, false), "Ready");
        assert_eq!(status_text(Link::Ready, "Cannot transcribe or start task", Lang::Zh, false, false), "就绪");
        assert_eq!(status_text(Link::Ready, "Cannot transcribe or start task", Lang::En, false, false), "Ready");
        assert_eq!(status_text(Link::Ready, "Task failed", Lang::Zh, false, false), "就绪");
        assert_eq!(status_text(Link::Ready, "Task exceeded its time limit", Lang::Zh, false, false), "就绪");
        assert_eq!(status_text(Link::Ready, "click Save", Lang::Zh, false, false), "就绪");
        assert_eq!(status_color(&colors, Link::Ready, "Listening", false, false), colors.landed);
        assert_eq!(status_color(&colors, Link::Ready, "Cannot transcribe or start task", false, false), colors.landed);
        assert_eq!(status_color(&colors, Link::Ready, "Task exceeded its time limit", false, false), colors.landed);
        assert_eq!(status_color(&colors, Link::Ready, "click Save", false, false), colors.landed);

        assert_eq!(status_text(Link::Ready, "Task failed", Lang::Zh, false, true), "失败了");
        assert_eq!(status_text(Link::Ready, "Task exceeded its time limit", Lang::Zh, false, true), "超时了");
        assert_eq!(status_text(Link::Ready, "Task ended without verification", Lang::Zh, false, true), "没核对完");
        assert_eq!(status_text(Link::Ready, "“scroll down” did not run: stopped", Lang::Zh, false, true), "没执行");
        assert_eq!(status_text(Link::Ready, "Invalid event or busy session", Lang::Zh, false, true), "这会儿忙");
        assert_eq!(status_text(Link::Ready, "No screen frame yet: Freefall needs Screen Recording to act.", Lang::Zh, false, true), "还没有画面");
        assert_eq!(status_text(Link::Ready, "The Demo model is scripted and runs in dry-run only.", Lang::Zh, false, true), "演示模型只能预演");
        assert_eq!(status_text(Link::Ready, "The Demo model is scripted and runs in dry-run only.", Lang::Zh, false, false), "就绪");
        assert_eq!(status_color(&colors, Link::Ready, "The Demo model is scripted and runs in dry-run only.", false, true), colors.cutaway);
        assert_eq!(status_color(&colors, Link::Ready, "Task exceeded its time limit", false, true), colors.cutaway);
        assert_eq!(status_color(&colors, Link::Ready, "Task failed", false, true), colors.cutaway);
        assert_eq!(status_color(&colors, Link::Ready, "Cannot transcribe or start task", true, false), colors.cutaway);
        assert_eq!(status_color(&colors, Link::Ready, "click Save", false, true), colors.canopy);
        assert_eq!(status_color(&colors, Link::Ready, "Listening", true, false), colors.canopy);

        assert_eq!(stored_phase("Cannot transcribe or start task", false, false), "");
        assert_eq!(stored_phase("Listening", false, false), "Listening");
        assert_eq!(stored_phase("Task failed", false, false), "");
        assert_eq!(stored_phase("Task failed", false, true), "Task failed");
        assert_eq!(stored_phase("click Save", false, false), "");
        assert_eq!(stored_phase("click Save", false, true), "click Save");
        assert_eq!(phase_after_tasks("Task exceeded its time limit", false), "");
        assert_eq!(phase_after_tasks("Listening", false), "Listening");
        assert_eq!(phase_after_tasks("click Save", true), "click Save");
    }

    #[test]
    fn chinese_status_lines_follow_the_window_language() {
        assert_eq!(shown_problem(Lang::Zh, "The brain disconnected. This window will try again."), "大脑断开了，窗口会再连。");
        assert_eq!(shown_problem(Lang::Zh, "Could not start the brain (freefall.exe): refused"), "大脑启动不了。");
        assert_eq!(
            shown_problem(Lang::Zh, "The brain did not start. The log is in %LOCALAPPDATA%\\Freefall\\brain.log (port 9)"),
            "大脑没启动。日志在 %LOCALAPPDATA%\\Freefall\\brain.log。"
        );
        assert_eq!(shown_problem(Lang::Zh, "The brain is not installed next to this app, and this project has no .venv\\Scripts\\freefall.exe"), "大脑没装在这个程序旁边。");
        assert_eq!(shown_problem(Lang::Zh, "drive mode needs the Esc and takeover hooks: denied"), "驱动模式需要 Esc 和接管钩子。");
        assert_eq!(
            shown_problem(Lang::Zh, "no app named \"Notes\" has a window on screen; nothing is captured instead"),
            "这个应用没有窗口，所以没有画面。"
        );
        assert_eq!(shown_caption(Lang::Zh, "no frame: access denied"), "没有画面");
        assert_eq!(shown_caption(Lang::Zh, "microphone: busy"), "麦克风没开");
        assert_eq!(shown_caption(Lang::Zh, "voice: the device stopped"), "说不了");
        assert_eq!(shown_caption(Lang::Zh, "speech: could not start"), "说不了");
        assert_eq!(shown_caption(Lang::Zh, "Cannot transcribe or start task"), "转写不了");
        assert_eq!(
            shown_caption(Lang::Zh, "Cannot transcribe: DeepSeek speech: no DEEPSEEK_API_KEY"),
            "转写不了。DeepSeek 语音: 没有 DEEPSEEK_API_KEY"
        );
        assert_eq!(
            shown_caption(Lang::En, "Cannot transcribe: DeepSeek speech: no DEEPSEEK_API_KEY"),
            "Cannot transcribe: DeepSeek speech: no DEEPSEEK_API_KEY"
        );
        assert_eq!(shown_caption(Lang::Zh, "no Gemini API key (set GEMINI_API_KEY)"), "实时对话需要 Gemini 的钥匙，现在这把开不了。");
        assert_eq!(shown_caption(Lang::Zh, "cannot start the live session"), "实时对话开不了。");
        assert_eq!(shown_caption(Lang::Zh, "You: 往下滚"), "你：往下滚");
        assert_eq!(shown_caption(Lang::En, "You: scroll"), "You: scroll");
        assert_eq!(block_reason("blocked: sending mail"), "sending mail");
        assert_eq!(confirm_title(Lang::Zh, "Send the message", 3.0), "Send the message（3 秒）");

        let mut snap = Snap::default();
        snap.link = Link::Ready;
        snap.lang = Lang::Zh;
        snap.problem.clear();
        snap.phase = "Listening".into();
        assert_eq!(banner(&snap), "你开口时才发送屏幕、语音和应用文字");
        snap.phase = "Cannot transcribe or start task".into();
        assert_eq!(banner(&snap), "你开口时才发送屏幕、语音和应用文字");
        snap.phase.clear();
        snap.caption = "microphone: denied".into();
        assert_eq!(banner(&snap), "麦克风没开");
        snap.caption.clear();
        snap.tasks.push(TaskFace { title: "Save".into(), state: "active".into(), notes: vec![] });
        snap.phase = "click Save".into();
        assert_eq!(banner(&snap), "正在把屏幕、语音和应用文字发给模型");

        let mut link = Connection { link: Link::Ready, problem: String::new(), caption: String::new() };
        apply_connection(&mut link, "voice: the device stopped");
        assert_eq!(link.link, Link::Ready);
        assert_eq!(link.caption, "voice: the device stopped");
        apply_connection(&mut link, "no frame: timeout");
        assert_eq!(link.link, Link::Ready);
        assert!(link.caption.starts_with("no frame"));
        apply_connection(&mut link, "frame ok");
        assert!(link.caption.is_empty(), "{}", link.caption);
        assert_eq!(link.link, Link::Ready);
        apply_connection(&mut link, "cannot start the live session");
        assert_eq!(link.link, Link::Ready);
        assert!(link.problem.is_empty());
        apply_connection(&mut link, "The brain disconnected. This window will try again.");
        assert_eq!(link.link, Link::Unreachable);
        assert_eq!(shown_problem(Lang::Zh, &link.problem), "大脑断开了，窗口会再连。");
        let mut spent = "speech: could not start".to_string();
        assert!(drop_spent_caption(&mut spent));
        assert!(spent.is_empty());
        let mut said = "You: hi".to_string();
        assert!(!drop_spent_caption(&mut said));
        assert_eq!(said, "You: hi");
    }

    #[test]
    fn a_finished_block_does_not_keep_the_stop_button() {
        let mut snap = Snap::default();
        snap.link = Link::Ready;
        snap.blocks.push("blocked: sending mail".into());
        snap.tasks.push(TaskFace { title: "Send".into(), state: "done".into(), notes: vec![] });
        let view = pop(&snap);
        assert!(view.stop.is_none());
        assert!(view.now.is_none());
        snap.tasks[0].state = "active".into();
        let view = pop(&snap);
        assert!(view.stop.is_some());
        assert_eq!(view.steps.len(), 1);
    }

    #[test]
    fn chinese_and_english_are_both_clickable() {
        let view = pop(&Snap::default());
        let frame = Frame::Popover(view.clone());
        assert_eq!(hit(&frame, view.zh.x + 4, view.zh.y + 4), Hit::Lang(Lang::Zh));
        assert_eq!(hit(&frame, view.en.x + 4, view.en.y + 4), Hit::Lang(Lang::En));
        assert!(view.settings.x + view.settings.w <= view.zh.x);
        assert!(view.en.x + view.en.w <= view.quit.x);
        assert_eq!(view.history.y, view.settings.y);
        assert_eq!(view.settings.y, view.quit.y);
    }

    #[test]
    fn quit_history_and_settings_are_on_the_footer() {
        let view = pop(&Snap::default());
        let frame = Frame::Popover(view.clone());
        let mid = |rect: Px| (rect.x + 4, rect.y + 4);
        assert_eq!(hit(&frame, mid(view.history).0, mid(view.history).1), Hit::History);
        assert_eq!(hit(&frame, mid(view.settings).0, mid(view.settings).1), Hit::Settings);
        assert_eq!(hit(&frame, mid(view.quit).0, mid(view.quit).1), Hit::Quit);
        assert_eq!(hit(&frame, mid(view.gear).0, mid(view.gear).1), Hit::Gear);
    }

    #[test]
    fn an_active_task_grows_a_now_card_with_stop() {
        let mut snap = Snap::default();
        snap.link = Link::Ready;
        snap.tasks.push(TaskFace { title: "Find Jev".into(), state: "active".into(), notes: vec!["click Search".into()] });
        snap.tasks.push(TaskFace { title: "Earlier".into(), state: "done".into(), notes: vec![] });
        let view = pop(&snap);
        assert!(view.stop.is_some());
        assert_eq!(view.steps.len(), 1);
        assert_eq!(view.recent.len(), 1);
        let frame = Frame::Popover(view.clone());
        let stop = view.stop.unwrap();
        assert_eq!(hit(&frame, stop.x + 2, stop.y + 2), Hit::Stop);
    }

    #[test]
    fn a_brain_error_does_not_mark_the_link_unreachable() {
        let mut link = Connection { link: Link::Ready, problem: String::new(), caption: "You: hi".into() };
        for sentence in [
            "Task ended without verification",
            "Task failed",
            "Task exceeded its time limit",
            "“scroll down” did not run: stopped",
            "Cannot transcribe or start task",
        ] {
            apply_connection(&mut link, sentence);
            assert_eq!(link.link, Link::Ready, "{sentence}");
            assert!(link.problem.is_empty(), "{sentence}");
            assert_eq!(link.caption, "You: hi");
        }
        apply_connection(&mut link, "The brain disconnected. This window will try again.");
        assert_eq!(link.link, Link::Unreachable);
    }

    #[test]
    fn a_finished_row_keeps_the_latest_note_and_stopped_is_a_warning() {
        let stopped = TaskFace {
            title: "打开记事本".into(),
            state: "stopped".into(),
            notes: vec!["first".into(), " ".into(), "已打开记事本".into()],
        };
        assert_eq!(task_row_text(&stopped), "打开记事本 \u{2014} 已打开记事本");
        assert!(task_warning(&stopped.state));
        let done = TaskFace { title: "打开记事本".into(), state: "done".into(), notes: vec!["已打开记事本".into()] };
        assert_eq!(task_row_text(&done), "打开记事本 \u{2014} 已打开记事本");
        assert!(!task_warning("done"));
        assert!(task_warning("failed"));
        assert!(task_warning("error"));
        assert!(!task_warning("active"));
        let bare = TaskFace { title: "Save".into(), state: "done".into(), notes: vec!["  ".into()] };
        assert_eq!(task_row_text(&bare), "Save");

        let mut snap = Snap::default();
        snap.link = Link::Ready;
        snap.tasks.push(stopped);
        let view = pop(&snap);
        assert_eq!(view.recent.len(), 1);
        assert!(view.now.is_none());
        snap.page = Page::History;
        let Frame::History(sheet) = layout(&snap) else { panic!("history") };
        assert_eq!(sheet.rows.len(), 1);
    }

    #[test]
    fn clock_lines_do_not_grow_the_popover() {
        let plain = pop(&Snap::default());
        let mut snap = Snap::default();
        snap.clocks = vec![
            "clock c1 obs=12.5 net=1 inf=300".into(),
            "c2".into(),
            "c3".into(),
            "c4".into(),
        ];
        let with = pop(&snap);
        assert_eq!(with.height, plain.height);
        assert_eq!(with.recent_label.y, plain.recent_label.y);
        assert!(with.note.y + with.note.h <= with.recent_rule.y);
    }

    #[test]
    fn the_talk_row_uses_the_macos_sentence() {
        assert_eq!(talk_hold(Lang::En), "Hold");
        assert_eq!(talk_key_name(Lang::En), "Right Ctrl");
        assert_eq!(talk_rest(Lang::En), "to talk from any app");
        assert_eq!(talk_hint(Lang::En), "Hold Right Ctrl to talk from any app");
        assert_eq!(instant_hint(Lang::En), "Instant: \u{201C}scroll down\u{201D}");
        assert_eq!(talk_hold(Lang::Zh), "按住");
        assert_eq!(talk_key_name(Lang::Zh), "右 Ctrl");
        assert_eq!(talk_rest(Lang::Zh), "在任何应用里说话");
        assert_eq!(text_live(Lang::En), "Live");
        assert_eq!(text_live(Lang::Zh), "实时");
        let view = pop(&Snap::default());
        assert!(view.field.y + view.field.h <= view.talk_hold.y);
        assert!(view.talk_hold.y + view.talk_hold.h <= view.live.y);
        assert!(view.talk_hold.x < view.talk_key.x);
        assert!(view.talk_key.x + view.talk_key.w <= view.talk_rest.x);
        assert!(view.talk_rest.x + view.talk_rest.w <= view.instant.x);
        assert!(view.instant.x + view.instant.w <= WIDTH - PAD);
        assert_eq!(view.talk_hold.y, view.instant.y);
    }

    #[test]
    fn the_popover_stacks_like_the_macos_popover() {
        let mut snap = Snap::default();
        snap.link = Link::Ready;
        snap.problem.clear();
        snap.tasks.push(TaskFace {
            title: "Search for Jev".into(),
            state: "active".into(),
            notes: vec!["Press Search".into()],
        });
        snap.tasks.push(TaskFace { title: "Earlier".into(), state: "done".into(), notes: vec![] });
        let view = pop(&snap);
        let sending = view.sending.expect("sending");
        let now = view.now.expect("now");
        let label = view.now_label.expect("now label");
        let rule = view.now_rule.expect("now rule");
        assert!(view.header.y < sending.y && sending.y < view.field.y);
        assert!(view.field.y < view.talk_hold.y && view.talk_hold.y < view.live.y);
        assert!(view.live.y < view.track.y && view.track.y < view.note.y);
        assert!(view.note.y + view.note.h <= rule.y);
        assert!(rule.y < label.y && label.y + label.h <= now.y);
        assert!(now.y + now.h <= view.recent_rule.y);
        assert!(view.recent_rule.y < view.recent_label.y);
        assert!(view.recent_label.y < view.recent[0].y);
        assert!(view.recent[0].y + view.recent[0].h <= view.footer_rule.y);
        assert!(view.footer_rule.y < view.history.y);
        assert!(view.history.x < view.settings.x && view.settings.x < view.quit.x);
        assert!(view.status_dot.x + view.status_dot.w <= view.status.x);
        assert!(view.status.x + view.status.w <= view.gear.x - 4);
        assert!(view.status_dot.x >= 110);
        let stop = view.stop.expect("stop");
        assert!(stop.x > view.now_title.expect("title").x);
        assert!(stop.y >= now.y && stop.y + stop.h <= now.y + now.h);
    }

    #[test]
    fn a_short_status_sits_closer_to_the_gear_than_a_long_one() {
        let mut ready = Snap::default();
        ready.link = Link::Ready;
        ready.problem.clear();
        let short = pop(&ready);
        ready.listening = true;
        ready.phase = "Cannot transcribe or start task".into();
        let long = pop(&ready);
        assert!(long.status.w > short.status.w);
        assert_eq!(short.status.x + short.status.w, long.status.x + long.status.w);
        assert!(short.status.w < 80, "Ready is {}", short.status.w);
    }

    #[test]
    fn settings_follow_the_macos_sections() {
        assert_eq!(text_model(Lang::En), "Provider and model");
        assert_eq!(text_model(Lang::Zh), "提供方和模型");
        assert_eq!(text_key(Lang::En), "Paste the key");
        assert_eq!(text_key(Lang::Zh), "粘贴钥匙");
        assert_eq!(text_models(Lang::En), "Models");
        assert_eq!(text_input_mode(Lang::En), "Input mode");
        assert_eq!(text_push_to_talk(Lang::En), "Push to talk");
        assert_eq!(text_push_to_talk(Lang::Zh), "按住说话");
        assert_eq!(text_stop_everything(Lang::En), "Stop everything");
        assert_eq!(text_confirm_cancel(Lang::En), "Confirm / cancel");
        assert_eq!(text_esc_twice(Lang::En), "Esc Esc");
        assert_eq!(text_return_key(Lang::En), "Return");
        assert_eq!(text_return_key(Lang::Zh), "回车");
        assert_eq!(text_share(Lang::En), "Share");
        assert_eq!(text_leaves(Lang::En), "What leaves this computer");
        assert_eq!(text_private_mode(Lang::En), "Private mode: one app");
        assert_eq!(text_private_mode(Lang::Zh), "隐私模式：一个应用");
        assert_eq!(text_choose(Lang::En, None), "Private mode: one app");
        assert_eq!(text_choose(Lang::En, Some("Notes")), "Private: Notes");
        assert!(text_model_hint(Lang::En).starts_with("Example: deepseek:deepseek-flash."));
        assert!(text_model_hint(Lang::En).contains("never over the network, never to files or logs."));
        assert!(text_model_hint(Lang::Zh).contains("不经过网络，不写入文件或日志。"));

        let mut snap = Snap::default();
        snap.page = Page::Settings;
        let Frame::Settings(sheet) = layout(&snap) else { panic!("settings") };
        assert!(sheet.back.y < sheet.track.y);
        assert!(sheet.track.y < sheet.mode_note.y);
        assert!(sheet.mode_note.y + sheet.mode_note.h <= sheet.model.y);
        assert!(sheet.model.y + sheet.model.h <= sheet.key.y);
        assert!(sheet.key.y + sheet.key.h <= sheet.save.y);
        assert!(sheet.save.y + sheet.save.h <= sheet.hint.y);
        assert!(sheet.hint.y + sheet.hint.h <= sheet.shortcuts.y);
        assert!(sheet.shortcuts.y + sheet.shortcuts.h <= sheet.screen.y);
        assert_eq!(sheet.screen.y, sheet.choose.y);
        assert!(sheet.screen.y < sheet.zh.y);
        assert_eq!(sheet.zh.y, sheet.en.y);
        let frame = Frame::Settings(sheet.clone());
        let mid = |rect: Px| (rect.x + rect.w / 2, rect.y + 4);
        assert_eq!(hit(&frame, mid(sheet.modes[0]).0, mid(sheet.modes[0]).1), Hit::Mode(Mode::DryRun));
        assert_eq!(hit(&frame, mid(sheet.modes[3]).0, mid(sheet.modes[3]).1), Hit::Mode(Mode::Guide));
        assert_eq!(hit(&frame, mid(sheet.screen).0, mid(sheet.screen).1), Hit::Screen);
        assert_eq!(hit(&frame, mid(sheet.choose).0, mid(sheet.choose).1), Hit::ChooseApp);
        assert_eq!(hit(&frame, mid(sheet.zh).0, mid(sheet.zh).1), Hit::Lang(Lang::Zh));
        assert_eq!(hit(&frame, mid(sheet.en).0, mid(sheet.en).1), Hit::Lang(Lang::En));
        assert_eq!(hit(&frame, mid(sheet.save).0, mid(sheet.save).1), Hit::SaveModel);
        assert_eq!(hit(&frame, mid(sheet.back).0, mid(sheet.back).1), Hit::Back);
    }
}

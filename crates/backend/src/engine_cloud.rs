//! 每句预连优先通道，慢时两家竞速。进程内连续失败短暂降级，备用失败仍能反向恢复。
//! 定稿只在 Audio::End 发一次；临时结果已上屏时不因收句超时重复输入。
use super::{Audio, Capture, Counts, Event, Source, doubao_turn, wetype};
use crate::{
    Result, race,
    recognition::{Decision, Health, decision, empty_notice},
    replay::Replay,
    settings::Engine,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::TryRecvError,
    },
    thread,
    time::{Duration, Instant},
};

/// 主通道多久没连好就同时连备用
const PATIENCE: Duration = Duration::from_millis(650);
/// 预先连好的放多久就不用了
const WARM_MAX_AGE: Duration = Duration::from_secs(10);
static HEALTH: std::sync::LazyLock<std::sync::Mutex<[Health; 2]>> =
    std::sync::LazyLock::new(Default::default);

/// 两家云端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Doubao,
    WeType,
}

impl Kind {
    fn record(self, success: bool) {
        HEALTH.lock().unwrap_or_else(|e| e.into_inner())[self as usize]
            .record(success, Instant::now());
    }

    fn of(engine: Engine) -> Self {
        match engine {
            Engine::Doubao => Self::Doubao,
            Engine::Wetype => Self::WeType,
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Doubao => Self::WeType,
            Self::WeType => Self::Doubao,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Doubao => "doubao",
            Self::WeType => "wetype",
        }
    }

    fn chinese(self) -> &'static str {
        match self {
            Self::Doubao => "豆包",
            Self::WeType => "微信",
        }
    }

    /// 连这一家（阻塞）；被取消返回 None
    fn connect(self, stop: &AtomicBool, context: Option<&str>) -> Result<Option<Turn>> {
        Ok(match self {
            Self::Doubao => doubao_turn::Turn::start(stop, context)?.map(Turn::Doubao),
            Self::WeType => wetype::Turn::start(stop)?.map(Turn::WeType),
        })
    }

    /// 在后台线程里连这一家
    fn spawn(self, stop: &Arc<AtomicBool>, context: &Option<String>) -> race::Pending<Turn> {
        let (stop, context) = (stop.clone(), context.clone());
        race::spawn(move || self.connect(&stop, context.as_deref()))
    }
}

/// 一句话正在用的那条连接
enum Turn {
    Doubao(doubao_turn::Turn),
    WeType(wetype::Turn),
}

impl Turn {
    fn finished(&self) -> bool {
        match self {
            Self::Doubao(t) => t.final_result,
            Self::WeType(t) => t.final_result,
        }
    }

    fn upload(&mut self, chunk: &[u8]) -> Result<()> {
        match self {
            Self::Doubao(turn) => turn.upload(chunk),
            Self::WeType(turn) => turn.upload(chunk),
        }
    }

    fn poll(
        &mut self,
        stop: &AtomicBool,
        counts: &mut Counts,
        output: &mut impl FnMut(Event) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Doubao(turn) => turn.poll(stop, counts, output),
            Self::WeType(turn) => turn.poll(stop, counts, output),
        }
    }

    fn finish(
        self,
        stop: &AtomicBool,
        counts: &mut Counts,
        output: &mut impl FnMut(Event) -> Result<()>,
    ) -> Result<String> {
        match self {
            Self::Doubao(turn) => turn.finish(stop, counts, output),
            Self::WeType(turn) => turn.finish(stop, counts, output),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Doubao(_) => Kind::Doubao,
            Self::WeType(_) => Kind::WeType,
        }
    }
}

/// 这一轮走哪家
struct Channel {
    primary: Kind,
    /// 带给豆包的热词提示（这一轮开始时读一次）
    context: Option<String>,
    /// 后台预先在连的下一句：哪家、什么时候开始连的
    warm: Option<(Kind, Instant, race::Pending<Turn>)>,
}

impl Channel {
    fn new(engine: Engine, context: Option<String>) -> Self {
        Self {
            primary: Kind::of(engine),
            context,
            warm: None,
        }
    }

    fn first(&self) -> Kind {
        let h = HEALTH.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if h[self.primary as usize].cooling(now) && !h[self.primary.other() as usize].cooling(now) {
            self.primary.other()
        } else {
            self.primary
        }
    }

    /// 在后台先把下一句要用的连好；已经有一个新鲜的就不重复连
    fn prepare(&mut self, stop: &Arc<AtomicBool>) {
        let kind = self.first();
        let fresh = self
            .warm
            .as_ref()
            .is_some_and(|(k, since, _)| *k == kind && since.elapsed() < WARM_MAX_AGE);
        if !fresh && !stop.load(Ordering::Acquire) {
            self.warm = Some((kind, Instant::now(), kind.spawn(stop, &self.context)));
        }
    }

    /// 新的一句：用预先连好的（没有就现连）；主通道慢或出错就抢着连备用，告诉面板这句走了哪家、等了多久
    fn start(
        &mut self,
        stop: &Arc<AtomicBool>,
        output: &mut impl FnMut(Event) -> Result<()>,
    ) -> Result<Option<Turn>> {
        let began = Instant::now();
        let kind = self.first();
        let pending = match self.warm.take() {
            Some((k, since, pending)) if k == kind && since.elapsed() < WARM_MAX_AGE => pending,
            _ => kind.spawn(stop, &self.context),
        };
        let cancelled = || stop.load(Ordering::Acquire);
        let won = race::first_ready(
            pending,
            || kind.other().spawn(stop, &self.context),
            PATIENCE,
            &cancelled,
        )
        .inspect_err(|_| {
            kind.record(false);
            kind.other().record(false);
        })?;
        let Some(won) = won else { return Ok(None) };
        let used = won.turn.kind();
        if won.primary_miss.is_some() {
            kind.record(false);
            eprintln!("连接降级：{} → {}", kind.chinese(), used.chinese());
        }
        output(Event::Channel {
            name: used.name(),
            fallback: used != self.primary,
            waited_ms: began.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
        })?;
        Ok(Some(won.turn))
    }
}

/// 断线只重放一次。已经显示的临时稿由同一句的定稿修订。
fn reconnect(
    stop: &AtomicBool,
    channel: &mut Channel,
    replay: &mut Replay,
    from: Kind,
    error: Box<dyn std::error::Error + Send + Sync>,
    output: &mut impl FnMut(Event) -> Result<()>,
) -> Result<Option<Turn>> {
    if stop.load(Ordering::Acquire) {
        return Ok(None);
    }
    from.record(false);
    if replay.retried() {
        return Err(error);
    }
    let to = from.other();
    eprintln!("重发：{} → {}", from.chinese(), to.chinese());
    output(Event::Activity("reconnecting"))?;
    let began = Instant::now();
    let context = channel.context.clone();
    let turn = replay
        .recover(
            error,
            || to.connect(stop, context.as_deref()),
            |turn, chunk| {
                if stop.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    turn.upload(chunk)
                }
            },
        )
        .inspect_err(|_| {
            if !stop.load(Ordering::Acquire) {
                to.record(false);
            }
        })?;
    if stop.load(Ordering::Acquire) {
        return Ok(None);
    }
    if let Some(turn) = turn.as_ref() {
        output(Event::Channel {
            name: turn.kind().name(),
            fallback: turn.kind() != channel.primary,
            waited_ms: began.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
        })?;
        output(Event::Activity("recognizing"))?;
    }
    Ok(turn)
}

fn retry_tail(
    stop: &AtomicBool,
    channel: &Channel,
    replay: &mut Replay,
    from: Kind,
    sustained: bool,
    primary_failed: bool,
    output: &mut impl FnMut(Event) -> Result<()>,
) -> Result<(String, bool)> {
    let Some(chunks) = replay.take_for_retry() else {
        if let Some(reason) = empty_notice(sustained, primary_failed) {
            output(Event::Activity(reason))?;
        }
        return Ok((String::new(), false));
    };
    let to = from.other();
    output(Event::Activity("reconnecting"))?;
    let retry_start = Instant::now();
    let context = channel.context.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_stop = cancelled.clone();
    // DNS、握手、重发、收尾共用一个期限。后台不持有上屏回调，迟到无法二次输入。
    let pending = race::spawn(move || {
        let Some(mut retry) = to.connect(&worker_stop, context.as_deref())? else {
            return Ok(None);
        };
        for chunk in chunks {
            if worker_stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            retry.upload(&chunk)?;
        }
        let mut partial = String::new();
        let final_text = retry.finish(&worker_stop, &mut Counts::default(), &mut |event| {
            if let Event::Speech(s) = event {
                partial = s.text;
            }
            Ok(())
        });
        let failed = final_text.is_err();
        let final_text = final_text.unwrap_or_default();
        let confirmed = !final_text.trim().is_empty();
        Ok(Some((
            if confirmed { final_text } else { partial },
            confirmed,
            failed,
        )))
    });
    let retry = wait_tail(
        pending,
        stop,
        &cancelled,
        retry_start,
        Duration::from_secs(4),
    );
    if stop.load(Ordering::Acquire) {
        return Ok((String::new(), false));
    }
    let (recovered, confirmed, failed) = retry
        .ok()
        .flatten()
        .unwrap_or_else(|| (String::new(), false, true));
    if confirmed || failed || sustained {
        to.record(confirmed);
    }
    eprintln!(
        "收句重试 channel={} elapsed_ms={} confirmed={} empty={}",
        to.name(),
        retry_start.elapsed().as_millis(),
        confirmed,
        recovered.is_empty()
    );
    if recovered.trim().is_empty() {
        if let Some(reason) = empty_notice(sustained, primary_failed && failed) {
            output(Event::Activity(reason))?;
        }
        return Ok((String::new(), false));
    } else {
        output(Event::Channel {
            name: to.name(),
            fallback: to != channel.primary,
            waited_ms: retry_start.elapsed().as_millis() as u32,
        })?;
    }
    Ok((recovered, confirmed))
}

fn emit_segment(
    text: &str,
    confirmed: bool,
    output: &mut impl FnMut(Event) -> Result<()>,
) -> Result<()> {
    // final_result 也用于收起临时稿，不能用它表示云端已确认指令。
    if !confirmed {
        output(Event::Activity("unconfirmed"))?;
    }
    output(Event::Speech(super::SpeechEvent {
        text: text.to_owned(),
        final_result: true,
    }))
}

#[test]
fn retained_text_is_marked_immediately_before_the_segment_ends() {
    for confirmed in [false, true] {
        let mut events = Vec::new();
        emit_segment("发送", confirmed, &mut |event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
        assert!(matches!(events.pop(),Some(Event::Speech(s)) if s.final_result && s.text=="发送"));
        if !confirmed {
            assert!(matches!(events.pop(), Some(Event::Activity("unconfirmed"))));
        }
        assert!(events.is_empty());
    }
}

fn wait_tail<T>(
    pending: race::Pending<T>,
    stop: &AtomicBool,
    cancelled: &AtomicBool,
    start: Instant,
    limit: Duration,
) -> Result<Option<T>> {
    let result = race::wait(pending, &|| {
        stop.load(Ordering::Acquire) || start.elapsed() >= limit
    });
    cancelled.store(true, Ordering::Release);
    if stop.load(Ordering::Acquire) || start.elapsed() >= limit {
        Ok(None)
    } else {
        result
    }
}

#[test]
fn exhausted_retry_only_notifies_for_speech_or_real_failure() {
    let channel = Channel::new(Engine::Doubao, None);
    let mut replay = Replay::default();
    replay.take_for_retry().unwrap();
    for (sustained, failed, expected) in [
        (false, false, None),
        (true, false, Some("no_result")),
        (false, true, Some("channel_failure")),
    ] {
        let mut notice = None;
        retry_tail(
            &AtomicBool::new(false),
            &channel,
            &mut replay,
            Kind::Doubao,
            sustained,
            failed,
            &mut |event| {
                if let Event::Activity(reason) = event {
                    notice = Some(reason);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(notice, expected);
    }
}

#[test]
fn silent_retry_times_out_and_rejects_late_text() {
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = AtomicBool::new(false);
    let result = wait_tail(
        rx,
        &AtomicBool::new(false),
        &cancel,
        Instant::now(),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(result.is_none());
    assert!(cancel.load(Ordering::Acquire));
    assert!(tx.send(Ok(Some("迟到"))).is_err());
}

fn split_tail(audio: Vec<u8>) -> [Audio; 3] {
    [
        Audio::End { sustained: false },
        Audio::Start,
        Audio::Chunk(audio),
    ]
}

#[test]
fn early_final_keeps_next_chunk_once() {
    let events = split_tail(vec![1, 2, 3]);
    assert!(
        matches!(&events,[Audio::End {..},Audio::Start,Audio::Chunk(bytes)] if bytes==&[1,2,3])
    );
}

/// 主人的热词（数据目录里的热词表，按现在的设置要不要带自带表）；读不到就没有提示
fn hints() -> Vec<String> {
    let settings = crate::settings::Settings::load_default().unwrap_or_default();
    crate::settings::Settings::data_dir()
        .map(|dir| crate::postprocess::hint_words(&settings, &dir))
        .unwrap_or_default()
}

pub fn run(
    source: Source,
    engine: Engine,
    stop: Arc<AtomicBool>,
    mut output: impl FnMut(Event) -> Result<()>,
) -> Result<String> {
    let mut capture = Capture::start(source, stop.clone());
    // 热词表带给豆包当提示（豆包是主通道还是备用都带；这一轮开始时读一次）
    let mut channel = Channel::new(engine, crate::doubao::context(&hints()));
    let mut turn: Option<Turn> = None;
    let mut counts = Counts::default();
    let mut ready = false;
    let mut text = String::new();
    let mut last_report = Instant::now();
    // 当前这句已上传的音频留底：连接断了重连后整句重发，每句只重试一次
    let mut replay = Replay::default();
    let mut visible = String::new();
    let mut hide_replay = false;
    let mut first_upload = None;

    // 云端提前结束时，先提交这一段，再把新音频作为下一段；不能向已经结束的会话上传。
    let mut pending = std::collections::VecDeque::new();
    loop {
        let event = pending
            .pop_front()
            .map(Ok)
            .unwrap_or_else(|| capture.input.try_recv());
        match event {
            Ok(Audio::Ready(device)) => {
                ready = true;
                if let Some(device) = device {
                    output(Event::Input {
                        name: device.name,
                        muted: device.muted,
                        volume: device.volume,
                    })?;
                }
                output(Event::Started)?;
                output(Event::Activity("armed"))?;
                channel.prepare(&stop);
            }
            Ok(Audio::Voice(pause_ms)) => output(Event::Voice { pause_ms })?,
            Ok(Audio::Start) => {
                if turn.is_some() {
                    return Err("overlapping speech turns".into());
                }
                if !stop.load(Ordering::Acquire) {
                    output(Event::Activity("connecting"))?;
                    replay = Replay::default();
                    visible.clear();
                    first_upload = None;
                    hide_replay = false;
                    // start 已经竞速过两家；不能把面板输出错误当作网络故障重试。
                    let started = channel.start(&stop, &mut output)?;
                    if !stop.load(Ordering::Acquire) {
                        turn = started;
                        output(Event::Activity("recognizing"))?;
                    }
                }
            }
            Ok(Audio::Chunk(audio)) => {
                if !stop.load(Ordering::Acquire) {
                    if turn.as_ref().is_some_and(Turn::finished) {
                        pending.extend(split_tail(audio));
                        continue;
                    }
                    replay.push(&audio);
                    if let Some(current) = turn.as_mut() {
                        first_upload.get_or_insert_with(Instant::now);
                        if let Err(error) = current.upload(&audio) {
                            // replay 里已经含这一块，重连时会一起重发
                            let from = current.kind();
                            hide_replay = !visible.is_empty();
                            turn = reconnect(
                                &stop,
                                &mut channel,
                                &mut replay,
                                from,
                                error,
                                &mut output,
                            )?;
                        }
                        counts.pieces += 1;
                    }
                }
            }
            Ok(Audio::End { sustained }) => {
                if let Some(ended) = turn.take() {
                    let began = Instant::now();
                    let (part, confirmed) = 'finish: {
                        let from = ended.kind();
                        let mut sink_failed = false;
                        let result = ended.finish(&stop, &mut counts, &mut |event| {
                            if hide_replay {
                                return Ok(());
                            }
                            if let Event::Speech(s) = &event {
                                visible.clone_from(&s.text);
                            }
                            output(event).inspect_err(|_| sink_failed = true)
                        });
                        if sink_failed {
                            return result;
                        }
                        if stop.load(Ordering::Acquire) {
                            break 'finish (String::new(), false);
                        }
                        let outcome = match &result {
                            Ok(s) if s.trim().is_empty() => "empty",
                            Ok(_) => "final",
                            Err(e)
                                if e.downcast_ref::<std::io::Error>()
                                    .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut) =>
                            {
                                "timeout"
                            }
                            Err(_) => "error",
                        };
                        let action = decision(
                            result.as_deref().unwrap_or_default(),
                            &visible,
                            result.is_err(),
                        );
                        eprintln!(
                            "收句 channel={} elapsed_ms={} outcome={} replay={} action={:?}",
                            from.name(),
                            began.elapsed().as_millis(),
                            outcome,
                            replay.retried(),
                            action
                        );
                        match action {
                            Decision::Accept => {
                                from.record(true);
                                break 'finish (result?, true);
                            }
                            Decision::Keep => {
                                from.record(false);
                                break 'finish (std::mem::take(&mut visible), false);
                            }
                            Decision::Retry => {
                                // Still retry short words, but don't downgrade a provider
                                // for correctly returning nothing on a noise burst.
                                if result.is_err() || sustained {
                                    from.record(false);
                                }
                                break 'finish retry_tail(
                                    &stop,
                                    &channel,
                                    &mut replay,
                                    from,
                                    sustained,
                                    result.is_err(),
                                    &mut output,
                                )?;
                            }
                        }
                    };
                    if !part.is_empty() && !stop.load(Ordering::Acquire) {
                        counts.finals += 1;
                        emit_segment(&part, confirmed, &mut output)?;
                    }
                    if text.len() + part.len() > (1 << 20) {
                        return Err("dictation text exceeds limit".into());
                    }
                    text.push_str(&part);
                    output(Event::Activity("paused"))?;
                    // 下一句先在后台连着
                    channel.prepare(&stop);
                }
            }
            Err(TryRecvError::Disconnected) => {
                capture.join()?;
                if !ready {
                    return Err("audio capture failed to initialize".into());
                }
                break;
            }
            Err(TryRecvError::Empty) => {
                if turn.as_ref().is_some_and(Turn::finished) {
                    thread::sleep(Duration::from_millis(10));
                }
                if turn.is_none() {
                    if ready {
                        // 预先连好的放太久了就换个新的
                        channel.prepare(&stop);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        if !stop.load(Ordering::Acquire) {
            if let Some(current) = turn.as_mut() {
                // 只有连接层的错才重连；output 回调（上屏）出的错照常往外抛
                let mut sink_failed = false;
                let polled = current.poll(&stop, &mut counts, &mut |event| {
                    if hide_replay {
                        return Ok(());
                    }
                    if let Event::Speech(s) = &event {
                        visible.clone_from(&s.text);
                    }
                    output(event).inspect_err(|_| sink_failed = true)
                });
                let polled = polled.and_then(|_| {
                    if first_upload.is_some_and(|start| {
                        crate::recognition::stalled(start.elapsed(), &visible, replay.retried())
                    }) && !current.finished()
                    {
                        eprintln!("首字等待超时 channel={}", current.kind().name());
                        Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
                    } else {
                        Ok(())
                    }
                });
                if let Err(error) = polled {
                    if sink_failed {
                        return Err(error);
                    }
                    let from = current.kind();
                    hide_replay = !visible.is_empty();
                    turn = reconnect(&stop, &mut channel, &mut replay, from, error, &mut output)?;
                }
            }
        }
        if last_report.elapsed() >= Duration::from_millis(250) {
            output(capture.signal.event(
                counts.pieces,
                counts.responses,
                counts.partials,
                counts.finals,
            ))?;
            last_report = Instant::now();
        }
    }
    output(capture.signal.event(
        counts.pieces,
        counts.responses,
        counts.partials,
        counts.finals,
    ))?;
    Ok(text)
}

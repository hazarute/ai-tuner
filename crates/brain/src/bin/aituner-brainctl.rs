//! `aituner-brainctl`: the command line of the brain.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use aituner_ai::{Lang, QualificationReport, max_exam_calls, qualify};
use aituner_brain::{
    BrainConfig, Clock, Env, ExecConfig, HistoryStore, HwdClient, Prompts, ProviderLookup,
    ProviderSelect, ProviderSource, SocketHwdClient, SystemClock, account, provider_source,
    secret_store_for,
};
use aituner_platform::SecretStore;
use aituner_schema::{
    BRAIN_IPC_VERSION, BrainRequest, BrainRequestEnvelope, BrainResponse, BrainResponseBody,
    BrainResponseEnvelope, BrainStatus, ConsultPace, GainStage, Goal, Language, TestMode,
    TrialMinutes, WaitReason,
};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// How long the brain may take to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Command line of the AI Tuner brain.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Socket of the brain. Without it the one in the config is used.
    #[arg(long, value_name = "PATH", global = true)]
    socket: Option<PathBuf>,
    /// Config file of the brain.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum Cmd {
    /// Show what the brain is doing.
    Status,
    /// Start tuning.
    Start {
        #[arg(long)]
        goal: GoalArg,
        #[arg(long)]
        mode: ModeArg,
    },
    /// Stop tuning.
    Stop,
    /// Test now the trial that waits for the computer to be used: the
    /// verified loads run at once, with you at the computer, and make it slow
    /// for the minutes of the trial. Answers with an error when nothing waits
    /// to be tested.
    TestNow,
    /// Set how often the model is asked again while asking leads to nothing:
    /// `frequent` (as often as it wanted; while asking leads to nothing, not
    /// more often than every 15 minutes),
    /// `gradual` (longer after each time in a row, the default) or `rare`
    /// (a long wait, longer still after each time in a row). The setting is
    /// kept and applies to the wait in progress.
    Pace { pace: PaceArg },
    /// Store an API key in the keyring. It is typed in, not shown.
    SetKey { provider: ProviderArg },
    /// Test whether the configured model can be trusted with the hardware.
    /// The verdict is kept: tuning does not examine a model that passed
    /// again.
    CheckModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GoalArg {
    CoolQuiet,
    CoolPerformance,
    // Also taken, not shown: `aituner-hwctl`'s spelling.
    #[value(alias("highest_performance"))]
    HighestPerformance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    IdleOnly,
    NormalUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PaceArg {
    Frequent,
    Gradual,
    Rare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProviderArg {
    Openrouter,
    Groq,
}

/// The request that carries `cmd` out, for the commands the brain handles.
fn request_for(cmd: &Cmd) -> Option<BrainRequest> {
    Some(match *cmd {
        Cmd::Status => BrainRequest::GetStatus,
        Cmd::Start { goal, mode } => BrainRequest::Start {
            goal: match goal {
                GoalArg::CoolQuiet => Goal::CoolQuiet,
                GoalArg::CoolPerformance => Goal::CoolPerformance,
                GoalArg::HighestPerformance => Goal::HighestPerformance,
            },
            test_mode: match mode {
                ModeArg::IdleOnly => TestMode::IdleOnly,
                ModeArg::NormalUse => TestMode::NormalUse,
            },
        },
        Cmd::Stop => BrainRequest::Stop,
        Cmd::TestNow => BrainRequest::TestNow,
        Cmd::Pace { pace } => BrainRequest::SetConsultPace {
            pace: match pace {
                PaceArg::Frequent => ConsultPace::Frequent,
                PaceArg::Gradual => ConsultPace::Gradual,
                PaceArg::Rare => ConsultPace::Rare,
            },
        },
        Cmd::SetKey { .. } | Cmd::CheckModel => return None,
    })
}

/// Sends `req` to the brain at `socket` and returns what to print.
async fn talk(socket: &Path, req: BrainRequest) -> Result<String, String> {
    let request = BrainRequestEnvelope {
        v: BRAIN_IPC_VERSION,
        id: 1,
        req,
    };
    let mut line = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let exchange = async {
        let mut stream = BufReader::new(UnixStream::connect(socket).await?);
        stream.write_all(&line).await?;
        let mut answer = String::new();
        stream.read_line(&mut answer).await?;
        std::io::Result::Ok(answer)
    };
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, exchange)
        .await
        .map_err(|_| format!("the brain did not answer within {ANSWER_TIMEOUT:?}"))?
        .map_err(|e| format!("cannot reach the brain at {}: {e}", socket.display()))?;
    let envelope: BrainResponseEnvelope =
        serde_json::from_str(&answer).map_err(|e| format!("unreadable answer: {e}"))?;
    match envelope.result {
        BrainResponseBody::Ok(BrainResponse::Status(status)) => Ok(render_status(&status)),
        BrainResponseBody::Ok(BrainResponse::Done) => Ok("done\n".into()),
        BrainResponseBody::Err(e) => Err(e.to_string()),
    }
}

/// What `test-now` prints: the loads make the computer slow, which is said
/// first, then what is held back, and then what the brain answered.
fn after_test_now(answer: &str) -> String {
    format!(
        "the test loads make the computer slow for the minutes of the trial; \
         it stops by itself, or with `aituner-brainctl stop`\n\
         where no trial waits, no load runs now: what was held back may be tried again\n{answer}"
    )
}

/// `text` from elsewhere, made unable to steer the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The name a value goes by on the wire.
fn wire_name(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// What a wait means and what the user can do about it, in Turkish and in
/// English. `None` where the status has more to say of it.
fn wait_sentence(why: WaitReason) -> Option<(&'static str, &'static str)> {
    Some(match why {
        WaitReason::NoApiKey => (
            "model sağlayıcısı için kayıtlı bir anahtar yok; `aituner-brainctl set-key` ile kaydedin",
            "no key for the model provider is stored; store one with `aituner-brainctl set-key`",
        ),
        WaitReason::KeyringUnavailable => (
            "anahtarlık kilitli ya da anahtarlığa erişilemiyor; kilidini açın, ayarlama kendiliğinden sürer",
            "the keyring is locked or cannot be reached; unlock it, and tuning goes on by itself",
        ),
        WaitReason::NoModel => (
            "model seçilmemiş; ayar dosyasında `model` değerini yazın ve beyni yeniden başlatın",
            "no model is chosen; set `model` in the configuration and start the brain again",
        ),
        WaitReason::NoConnection => (
            "model sağlayıcısına ulaşılamıyor; kendiliğinden yeniden denenir",
            "the model provider cannot be reached; it is tried again by itself",
        ),
        WaitReason::ProviderRefused => (
            "sağlayıcı anahtarı ya da isteği reddetti; anahtarı ve modeli gözden geçirin, ardından \
             `aituner-brainctl start` kullanın",
            "the provider refused the key or the request; check the key and the model, then use \
             `aituner-brainctl start`",
        ),
        WaitReason::BudgetExhausted => (
            "aylık bütçe doldu; modele gelecek ay ya da `monthly_budget_usd` yükseltilip beyin \
             yeniden başlatıldığında sorulur",
            "the monthly budget is used up; the model is asked again next month, or with a higher \
             `monthly_budget_usd` once the brain was started again",
        ),
        WaitReason::CallLimit => (
            "modele günlük soru sınırı doldu ya da sorular şu anda sayılamıyor; ayarlama \
             kendiliğinden sürer, sınır dolduysa en geç bir sonraki UTC gününde",
            "the daily number of model calls is used up, or the calls cannot be counted now; \
             tuning goes on by itself, on the next UTC day at the latest where it is the number",
        ),
        WaitReason::NotIdle => (
            "testler siz bilgisayarın başında değilken yapılır",
            "the tests run while you are away from the computer",
        ),
        WaitReason::IdleUnsupported => (
            "bu sistem ne zaman uzakta olduğunuzu anlayamıyor; `aituner-brainctl start` komutunu \
             `normal-use` moduyla kullanın",
            "this system cannot tell when you are away; use `aituner-brainctl start` with \
             `normal-use` mode",
        ),
        WaitReason::HwdUnavailable => (
            "donanım servisi yanıt vermiyor ya da açılışını bitirmedi; kendiliğinden yeniden denenir",
            "the hardware service does not answer or has not finished starting; it is tried again \
             by itself",
        ),
        WaitReason::HwdMonitorOnly => (
            "donanım servisi yalnızca izliyor, hiçbir şeyi değiştirmiyor; değiştirmesi için bir kez \
             `aituner-hwctl accept-risk` gerekir, başka nedenleri `aituner-hwctl events` gösterir",
            "the hardware service only watches and changes nothing; `aituner-hwctl accept-risk` is \
             needed once before it does, and `aituner-hwctl events` shows other causes",
        ),
        WaitReason::HwdGuardTripped => (
            "açılıştaki yinelenen çökmelerden sonra donanım servisi fabrika değerlerinde kalıyor; \
             `aituner-hwctl ack-guard` ayarlamanın sürmesini sağlar",
            "the hardware service keeps factory values after repeated crashes at start; \
             `aituner-hwctl ack-guard` lets tuning go on",
        ),
        WaitReason::CandidateActive => (
            "donanımda başkasının denediği bir ayar var; korunduğunda ya da geri alındığında \
             ayarlama sürer",
            "a setting that somebody else is trying out is on the hardware; tuning goes on once it \
             is kept or taken back",
        ),
        WaitReason::LkgSettling => (
            "bir sonraki boost adımı, korunan değer bir süre sorunsuz kalana kadar bekler; bir şey \
             yapmanız gerekmez",
            "the next boost step waits until the kept value has held for a while; nothing needs to \
             be done",
        ),
        WaitReason::InvalidAnswer => (
            "model art arda birkaç kullanılamaz yanıt verdi; sürdürmek için `aituner-brainctl \
             start` kullanın ya da başka bir model seçin",
            "the model gave several unusable answers in a row; use `aituner-brainctl start` to go \
             on, or choose another model",
        ),
        WaitReason::ModelNotQualified => (
            "model sınavı geçemedi; `aituner-brainctl start` sınavı bir kez daha verir, ya da başka \
             bir model seçin",
            "the model failed the exam; `aituner-brainctl start` gives it once more, or choose \
             another model",
        ),
        WaitReason::BenchFailed => (
            "bir test çalıştırılamadı, donanım günlüğü okunamadı ya da ilerleme kaydedilemedi; \
             kendiliğinden yeniden denenir",
            "a test could not be run, the hardware log not be read or the progress not be saved; \
             it is tried again by itself",
        ),
        WaitReason::NotEnoughUse => (
            "ayarlama için bilgisayarın kullanılması gerekiyor; `idle-only` modu kendi kendine test eder",
            "tuning needs the computer to be used; `idle-only` mode tests by itself",
        ),
        WaitReason::TrialNeedsUse | WaitReason::KnobNotOffered => return None,
    })
}

fn render_status(status: &BrainStatus) -> String {
    // Goals and modes are shown as `start` takes them.
    let argument = |value: String| value.replace('_', "-");
    let said = |(tr, en): (&'static str, &'static str)| match status.language {
        Language::Tr => tr,
        Language::En => en,
    };
    let mut lines = vec![format!("stage: {}", wire_name(&status.stage))];
    if let Some(why) = status.waiting {
        lines.push(format!("waiting for: {}", wire_name(&why)));
        lines.extend(wait_sentence(why).map(|both| said(both).to_owned()));
        if why == WaitReason::KnobNotOffered {
            if status.missing_knobs.is_empty() {
                let both = (
                    "donanım servisi bu evrenin bir ayarını şu anda sunmuyor",
                    "a knob of the current phase is not offered by the hardware daemon",
                );
                lines.push(said(both).into());
            } else {
                let names: Vec<_> = status
                    .missing_knobs
                    .iter()
                    .map(|k| printable(k.as_str()))
                    .collect();
                let missing = said(("eksik ayarlar", "missing knobs"));
                lines.push(format!("{missing}: {}", names.join(", ")));
            }
        }
        if why == WaitReason::TrialNeedsUse {
            let line = match (
                status.idle_test_possible,
                status.idle_test_for_trial,
                status.idle_test_after_return,
            ) {
                (true, true, _) => (
                    "deneme, ayarladığı çekirdeklerin kullanılmasını bekliyor; siz uzaktayken beyin onları \
                     kendisi de test eder; hemen test etmek için `aituner-brainctl test-now` \
                     çalıştırın ya da `idle-only` modunu seçin",
                    "the trial needs the cores it tunes to be used; the brain also tests them by \
                     itself while you are away; run `aituner-brainctl test-now` to test it at once, \
                     or choose `idle-only` mode",
                ),
                (false, _, _) => (
                    "deneme, ayarladığı çekirdeklerin kullanılmasını bekliyor; bu sistem ne zaman uzakta \
                     olduğunuzu anlayamıyor, bu yüzden hemen test etmek için `aituner-brainctl \
                     test-now` çalıştırın ya da `idle-only` modunu seçin",
                    "the trial needs the cores it tunes to be used; this system cannot tell when \
                     you are away, so run `aituner-brainctl test-now` to test it at once, or \
                     choose `idle-only` mode",
                ),
                (true, false, true) => (
                    "deneme, ayarladığı çekirdeklerin kullanılmasını bekliyor; bilgisayara döndüğünüzü \
                     görüp siz yeniden ayrıldığınızda beyin onları kendisi test eder; hemen test \
                     etmek için `aituner-brainctl test-now` çalıştırın ya da `idle-only` modunu seçin",
                    "the trial needs the cores it tunes to be used; the brain tests them by \
                     itself once it has seen you back at the computer and you leave it again; run \
                     `aituner-brainctl test-now` to test it at once, or choose `idle-only` mode",
                ),
                (true, false, false) => (
                    "deneme, ayarı donanımdayken bilgisayarın kullanılmasını bekliyor; siz uzaktayken beyin \
                     bu denemeyi kendisi test etmez; hemen test etmek için `aituner-brainctl \
                     test-now` çalıştırın ya da `idle-only` modunu seçin",
                    "the trial waits for the computer to be used while its setting is on; the brain \
                     does not test this trial by itself while you are away; run `aituner-brainctl \
                     test-now` to test it at once, or choose `idle-only` mode",
                ),
            };
            lines.push(said(line).into());
        }
    }
    if let Some(wait) = &status.limit_trial_wait {
        lines.push(printable(wait));
    }
    let told = [
        &status.stopped_crash,
        &status.trial_trouble,
        &status.loads_held,
        &status.history_trouble,
    ];
    for told in told {
        lines.extend(told.as_deref().map(printable));
    }
    if status.awake_lock_missing {
        let both = (
            "test için bilgisayarın uyanık kalması sağlanamadı; yükler sırasında uykuya geçebilir",
            "the computer was not kept awake for the test; it may sleep during the loads",
        );
        lines.push(said(both).into());
    }
    if status.limit_trials_stopped {
        let both = (
            "yinelenen hatalardan, işlemcinin fabrika voltaj ayarlarındaki bir hatadan (bilgisayar çöktü, makine kontrolü hatası verdi, aşırı ısındı, yanlış hesapladı ya da test yükü çöktü) sonra ya da hız ölçülemediği için sınır denemeleri durduruldu; yeniden izin vermek için `start` ile tekrar başlatın",
            "limit trials stopped after repeated failures, after a failure at the CPU's factory voltage settings (the computer crashed, raised a machine check, overheated or computed wrongly, or a test load crashed), or because the speed could not be measured; start again to allow them",
        );
        lines.push(said(both).into());
    }
    if let Some(goal) = status.goal {
        lines.push(format!("goal: {}", argument(wire_name(&goal))));
    }
    if let Some(mode) = status.test_mode {
        lines.push(format!("mode: {}", argument(wire_name(&mode))));
    }
    if let Some(phase) = &status.phase_id {
        lines.push(format!("phase: {}", printable(phase)));
    }
    if let Some(TrialMinutes { planned, finished }) = status.trial_minutes {
        lines.push(match status.language {
            Language::Tr => {
                format!("denemenin testleri: {planned} dakikanın {finished} dakikası bitti")
            }
            Language::En => {
                format!("tests of the trial: {finished} of {planned} minutes finished")
            }
        });
    }
    lines.extend(status.kept_loads.as_deref().map(printable));
    lines.extend(status.kept_gain.as_deref().map(printable));
    lines.extend(gain_line(status, SystemClock.now_unix_ms()));
    let model_said = |explain: &String| {
        let explain = printable(explain);
        format!("the model said (its own words): {explain}")
    };
    // While limit trials are stopped it is the program that says why.
    lines.extend(status.last_explain.as_ref().map(|explain| {
        if status.limit_trials_stopped {
            format!("last explanation: {}", printable(explain))
        } else {
            model_said(explain)
        }
    }));
    lines.extend(status.model_explain.as_ref().map(model_said));
    lines.push(format!(
        "cost this month: ${:.4} ({} calls of unknown price)",
        status.month_cost_usd, status.cost_unknown_calls
    ));
    lines.push(format!("calls today: {}", status.calls_today));
    lines.push(format!("consult pace: {}", wire_name(&status.consult_pace)));
    lines.join("\n") + "\n"
}

/// How the measurement of the gain stands, where `kept_gain` does not say it.
fn gain_line(status: &BrainStatus, now_ms: u64) -> Option<String> {
    let told = status.gain_measurement.as_ref()?;
    let left = told
        .not_before_ms
        .unwrap_or_default()
        .saturating_sub(now_ms);
    let left = left.div_ceil(60_000);
    let (en, tr) = match told.state {
        GainStage::Due => (
            "the gain of the kept values is measured as soon as you are away".into(),
            "korunan değerlerin kazancı, siz bilgisayarın başından ayrılınca ölçülecek".into(),
        ),
        GainStage::Running => (
            "the gain of the kept values is being measured; using the computer discards this measurement".into(),
            "korunan değerlerin kazancı ölçülüyor; bilgisayarı kullanmak bu ölçümü boşa çıkarır".into(),
        ),
        GainStage::Waits => (
            "the gain of the kept values is not measured yet".into(),
            "korunan değerlerin kazancı henüz ölçülmedi".into(),
        ),
        GainStage::PutOff => (
            format!("the measurement of the gain of the kept values is put off; the next try is in {left} minutes at the earliest"),
            format!("korunan değerlerin kazancını ölçmek ertelendi, en erken {left} dakika sonra yeniden denenecek"),
        ),
        GainStage::NotMeasured if status.kept_gain.is_none() => (
            "the gain of the kept values is not measured".into(),
            "korunan değerlerin kazancı ölçülmüyor".into(),
        ),
        GainStage::NotMeasured | GainStage::Measured => return None,
    };
    let line: String = match status.language {
        Language::En => en,
        Language::Tr => tr,
    };
    Some(match &told.reason {
        Some(reason) => format!("{line}: {}", printable(reason)),
        None => line,
    })
}

/// Asks for the key of `provider` with `read_key` and stores it.
async fn set_key(
    store: &dyn SecretStore,
    provider: ProviderSelect,
    read_key: impl FnOnce(&str) -> std::io::Result<String>,
) -> Result<String, String> {
    let name = account(provider);
    let key = read_key(&format!("API key for {name} (not shown): "))
        .map_err(|e| format!("cannot read the key: {e}"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err("no key was typed".into());
    }
    store
        .set(name, key)
        .await
        .map_err(|e| format!("cannot store the key: {e}"))?;
    Ok(format!("the key for {name} is stored in the keyring\n"))
}

/// Gives the model of `cfg` the exam, within the limits on calls and money,
/// and keeps the verdict where the brain finds it: a model that passed is not
/// examined again when tuning starts. `Err` also when it does not pass, and
/// when the provider failed, which is no verdict and is not kept.
async fn check_model(
    providers: ProviderSource,
    lang: Lang,
    cfg: &BrainConfig,
    history: &HistoryStore,
    real_hardware: bool,
    now_ms: u64,
) -> Result<String, String> {
    let max_calls = max_exam_calls(real_hardware);
    let provider = match providers().await {
        ProviderLookup::Ready(provider) => provider,
        ProviderLookup::NoKey => {
            return Err(format!(
                "no API key; store one with: aituner-brainctl set-key {}",
                account(cfg.provider)
            ));
        }
        ProviderLookup::KeyringUnavailable => {
            return Err("the keyring is locked or cannot be reached".into());
        }
        ProviderLookup::NoModel => return Err("no model is set in the config".into()),
    };
    let calls = history.calls_on_day(now_ms).map_err(|e| e.to_string())?;
    if calls.saturating_add(max_calls) > cfg.max_calls_per_day {
        return Err(format!(
            "the exam needs up to {max_calls} calls; {calls} were made today and \
             max_calls_per_day is {}",
            cfg.max_calls_per_day
        ));
    }
    if let Some(budget) = cfg.monthly_budget_usd {
        let spent = history.month_cost(now_ms).map_err(|e| e.to_string())?.usd;
        if spent >= budget {
            return Err(format!("the monthly budget of ${budget} is used up"));
        }
    }
    let report = qualify(provider.as_ref(), lang, real_hardware).await;
    // They cost like any other call, so they count like any other.
    for call in &report.calls {
        if let Err(e) = history.record_call(provider.name(), call, now_ms) {
            eprintln!("aituner-brainctl: cannot record a model call: {e}");
        }
    }
    if report.provider_error.is_none() {
        // The names the brain looks the verdict up by.
        let exec = ExecConfig::from(cfg);
        let summary = report.summary();
        if let Err(e) = history.record_qualification(
            &exec.provider,
            &exec.model,
            report.passed,
            real_hardware,
            &summary,
            now_ms,
        ) {
            eprintln!("aituner-brainctl: cannot record the verdict: {e}");
        }
    }
    verdict(&report)
}

fn verdict(report: &QualificationReport) -> Result<String, String> {
    let mut text = String::new();
    for scenario in &report.scenarios {
        let outcome = if scenario.passed { "passed" } else { "failed" };
        let reason = printable(&scenario.reason);
        // Writing to a String cannot fail.
        let _ = writeln!(text, "{}: {outcome}. {reason}", scenario.name);
    }
    if report.provider_error.is_some() {
        text.push_str(
            "the exam could not be finished because the provider failed; \
             that says nothing about the model and nothing was recorded\n",
        );
        Err(text)
    } else if report.passed {
        text.push_str("the model passed the exam\n");
        Ok(text)
    } else {
        text.push_str("the model did not pass the exam; choose another one\n");
        Err(text)
    }
}

async fn run(args: Args) -> Result<String, String> {
    let config = || {
        BrainConfig::load(args.config.as_deref(), &Env::from_process()).map_err(|e| e.to_string())
    };
    if let Some(req) = request_for(&args.command) {
        // With a socket given, the config is not needed at all.
        let socket = match &args.socket {
            Some(socket) => socket.clone(),
            None => config()?.socket,
        };
        let answer = talk(&socket, req).await?;
        return Ok(if args.command == Cmd::TestNow {
            after_test_now(&answer)
        } else {
            answer
        });
    }
    let cfg = config()?;
    // The user is at the terminal and can answer a prompt.
    let secrets = secret_store_for(cfg.platform, Prompts::Allowed);
    if let Cmd::SetKey { provider } = args.command {
        let provider = match provider {
            ProviderArg::Openrouter => ProviderSelect::Openrouter,
            ProviderArg::Groq => ProviderSelect::Groq,
        };
        return set_key(secrets.as_ref(), provider, |prompt| {
            rpassword::prompt_password(prompt)
        })
        .await;
    }
    let history = HistoryStore::open_in(&cfg.data_dir).map_err(|e| e.to_string())?;
    // Without an answer the rules of real hardware are shown: who passes with
    // them has passed for the simulator too.
    let status = SocketHwdClient::new(&cfg.hwd_socket).status().await;
    let real_hardware = status.map_or(true, |s| s.real_hardware);
    check_model(
        provider_source(&cfg, secrets),
        ExecConfig::from(&cfg).lang,
        &cfg,
        &history,
        real_hardware,
        SystemClock.now_unix_ms(),
    )
    .await
}

#[tokio::main]
async fn main() -> ExitCode {
    // Wrong usage ends here with exit code 2.
    match run(Args::parse()).await {
        Ok(output) => {
            print!("{output}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("aituner-brainctl: {}", e.trim_end());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aituner_ai::testing::FakeProvider;
    use aituner_ai::{CallRecord, Provider};
    use aituner_brain::{
        BrainControl, Command, MAX_LINE_BYTES, PaceSetting, PlatformSelect, ProviderLookup, bind,
        serve,
    };
    use aituner_platform::MemorySecretStore;
    use aituner_schema::{GainMeasurement, Stage};
    use tokio::sync::{mpsc, watch};

    use super::*;

    fn parse(args: &[&str]) -> Result<Args, i32> {
        let line = std::iter::once("aituner-brainctl").chain(args.iter().copied());
        Args::try_parse_from(line).map_err(|e| e.exit_code())
    }

    #[test]
    fn the_third_goal_is_started_as_highest_performance() {
        let args = [
            "start",
            "--goal",
            "highest-performance",
            "--mode",
            "idle-only",
        ];
        assert_eq!(
            parse(&args).map(|args| args.command),
            Ok(Cmd::Start {
                goal: GoalArg::HighestPerformance,
                mode: ModeArg::IdleOnly
            })
        );
    }

    /// The spelling of `aituner-hwctl` is taken, but neither help nor an error
    /// names it.
    #[test]
    fn the_other_tools_spelling_of_the_third_goal_is_taken_and_not_shown() {
        let args = [
            "start",
            "--goal",
            "highest_performance",
            "--mode",
            "idle-only",
        ];
        assert_eq!(
            parse(&args).map(|args| args.command),
            Ok(Cmd::Start {
                goal: GoalArg::HighestPerformance,
                mode: ModeArg::IdleOnly
            })
        );
        for args in [&["start", "--help"][..], &["start", "--goal", "nothing"]] {
            let line = std::iter::once("aituner-brainctl").chain(args.iter().copied());
            let shown = Args::try_parse_from(line).unwrap_err().to_string();
            assert!(shown.contains("highest-performance"), "{shown}");
            assert!(!shown.contains("highest_performance"), "{shown}");
        }
    }

    #[test]
    fn command_names() {
        let command = |args: &[&str]| parse(args).unwrap().command;
        assert_eq!(command(&["status"]), Cmd::Status);
        assert_eq!(command(&["stop"]), Cmd::Stop);
        assert_eq!(command(&["test-now"]), Cmd::TestNow);
        assert_eq!(command(&["check-model"]), Cmd::CheckModel);
        for (name, provider) in [
            ("openrouter", ProviderArg::Openrouter),
            ("groq", ProviderArg::Groq),
        ] {
            assert_eq!(command(&["set-key", name]), Cmd::SetKey { provider });
        }
        for (goal_name, goal) in [
            ("cool-quiet", Goal::CoolQuiet),
            ("cool-performance", Goal::CoolPerformance),
            ("highest-performance", Goal::HighestPerformance),
        ] {
            for (mode_name, test_mode) in [
                ("idle-only", TestMode::IdleOnly),
                ("normal-use", TestMode::NormalUse),
            ] {
                let cmd = command(&["start", "--goal", goal_name, "--mode", mode_name]);
                assert_eq!(
                    request_for(&cmd),
                    Some(BrainRequest::Start { goal, test_mode })
                );
            }
        }
        for (name, pace) in [
            ("frequent", ConsultPace::Frequent),
            ("gradual", ConsultPace::Gradual),
            ("rare", ConsultPace::Rare),
        ] {
            let cmd = command(&["pace", name]);
            assert_eq!(
                request_for(&cmd),
                Some(BrainRequest::SetConsultPace { pace })
            );
        }
        assert_eq!(request_for(&Cmd::Status), Some(BrainRequest::GetStatus));
        assert_eq!(request_for(&Cmd::Stop), Some(BrainRequest::Stop));
        assert_eq!(request_for(&Cmd::TestNow), Some(BrainRequest::TestNow));
        assert_eq!(request_for(&Cmd::CheckModel), None);
    }

    #[test]
    fn options_go_before_or_after_the_command() {
        let before = parse(&["--socket", "/s", "--config", "/c", "status"]).unwrap();
        let after = parse(&["status", "--socket", "/s", "--config", "/c"]).unwrap();
        for args in [before, after] {
            assert_eq!(args.socket, Some("/s".into()));
            assert_eq!(args.config, Some("/c".into()));
        }
    }

    #[test]
    fn wrong_usage_exits_with_2() {
        for args in [
            &[][..],
            &["set-key", "anthropic"],
            &["set-key"],
            // The key is never an argument: it would stay in the history.
            &["set-key", "groq", "test-key-not-real"],
            &["start", "--goal", "cool-quiet"],
            &["start", "--goal", "faster", "--mode", "idle-only"],
            &["reboot"],
            // A pace is one of three names, never minutes.
            &["pace"],
            &["pace", "30"],
            &["pace", "sometimes"],
        ] {
            assert_eq!(parse(args).unwrap_err(), 2, "{args:?}");
        }
    }

    #[tokio::test]
    async fn set_key_stores_the_trimmed_key() {
        let store = MemorySecretStore::default();
        let said = set_key(&store, ProviderSelect::Groq, |_| {
            Ok("  test-key-not-real \n".into())
        })
        .await
        .unwrap();
        assert!(!said.contains("test-key-not-real"), "{said}");
        assert_eq!(
            store.get("groq").await,
            Ok(Some("test-key-not-real".into()))
        );
    }

    #[tokio::test]
    async fn set_key_refuses_an_empty_or_unread_key() {
        let store = MemorySecretStore::default();
        let blank = set_key(&store, ProviderSelect::Groq, |_| Ok("  ".into())).await;
        assert!(blank.is_err(), "{blank:?}");
        let unread = set_key(&store, ProviderSelect::Groq, |_| {
            Err(std::io::Error::other("no terminal"))
        })
        .await;
        assert!(unread.unwrap_err().contains("no terminal"));
        assert_eq!(store.get("groq").await, Ok(None));
    }

    #[tokio::test]
    async fn set_key_fails_without_keyring() {
        let none = secret_store_for(PlatformSelect::None, Prompts::Allowed);
        let error = set_key(none.as_ref(), ProviderSelect::Openrouter, |_| {
            Ok("test-key-not-real".into())
        })
        .await
        .unwrap_err();
        assert!(error.contains("not available"), "{error}");
        assert!(!error.contains("test-key-not-real"), "{error}");
    }

    fn status() -> BrainStatus {
        BrainStatus {
            stage: Stage::Stopped,
            goal: None,
            test_mode: None,
            phase_id: None,
            last_explain: None,
            month_cost_usd: 0.0,
            cost_unknown_calls: 0,
            calls_today: 0,
            waiting: None,
            consult_pace: ConsultPace::Gradual,
            trial_waits: false,
            awake_lock_missing: false,
            idle_test_possible: false,
            idle_test_for_trial: false,
            idle_test_after_return: false,
            limit_trials_stopped: false,
            missing_knobs: Vec::new(),
            limit_trial_wait: None,
            loads_held: None,
            history_trouble: None,
            trial_trouble: None,
            stopped_crash: None,
            language: Default::default(),
            model_explain: None,
            kept_loads: None,
            kept_gain: None,
            gain_measurement: None,
            trial_minutes: None,
        }
    }

    #[test]
    fn missing_knobs_status_names_them() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Waiting,
            waiting: Some(WaitReason::KnobNotOffered),
            missing_knobs: vec![aituner_schema::KnobId::try_from("cpu.co.core0").unwrap()],
            limit_trial_wait: None,
            ..status()
        });
        assert!(shown.contains("knob_not_offered"), "{shown}");
        assert!(shown.contains("cpu.co.core0"), "{shown}");
    }

    #[test]
    fn status_is_readable() {
        let stopped = render_status(&status());
        assert!(stopped.lines().any(|l| l == "stage: stopped"), "{stopped}");
        assert!(
            stopped.lines().any(|l| l == "consult pace: gradual"),
            "{stopped}"
        );
        let full = render_status(&BrainStatus {
            stage: Stage::Waiting,
            goal: Some(Goal::CoolQuiet),
            test_mode: Some(TestMode::IdleOnly),
            phase_id: Some("p1".into()),
            // Text of the model must not steer the terminal.
            last_explain: Some("lower\u{1b}[2J core".into()),
            month_cost_usd: 1.5,
            cost_unknown_calls: 2,
            calls_today: 3,
            waiting: Some(WaitReason::NoApiKey),
            consult_pace: ConsultPace::Rare,
            trial_waits: false,
            awake_lock_missing: false,
            idle_test_possible: false,
            idle_test_for_trial: false,
            idle_test_after_return: false,
            limit_trials_stopped: false,
            missing_knobs: Vec::new(),
            limit_trial_wait: None,
            loads_held: None,
            history_trouble: None,
            trial_trouble: None,
            stopped_crash: None,
            language: Default::default(),
            model_explain: None,
            kept_loads: None,
            kept_gain: None,
            gain_measurement: None,
            trial_minutes: None,
        });
        for line in [
            "stage: waiting",
            "waiting for: no_api_key",
            "goal: cool-quiet",
            "mode: idle-only",
            "phase: p1",
            "the model said (its own words): lower [2J core",
            "cost this month: $1.5000 (2 calls of unknown price)",
            "calls today: 3",
            "consult pace: rare",
        ] {
            assert!(full.lines().any(|l| l == line), "{line}: {full}");
        }
    }

    /// What the program has on record stands apart from what the model says.
    #[test]
    fn the_record_of_the_program_and_the_words_of_the_model_are_told_apart() {
        let of = |limit_trials_stopped| {
            render_status(&BrainStatus {
                kept_loads: Some("Kept values: core 1 at -5.".into()),
                kept_gain: Some("What they gain: nothing.".into()),
                last_explain: Some("all is tested".into()),
                limit_trials_stopped,
                ..status()
            })
        };
        let has = |text: &str, line: &str| text.lines().any(|l| l == line);
        let text = of(false);
        assert!(has(&text, "Kept values: core 1 at -5."), "{text}");
        assert!(has(&text, "What they gain: nothing."), "{text}");
        assert!(has(&text, "the model said (its own words): all is tested"));
        // Then it is the program that says why.
        let text = of(true);
        assert!(has(&text, "last explanation: all is tested"), "{text}");
    }

    #[test]
    fn the_status_says_how_much_of_the_trial_is_done() {
        for (language, line) in [
            (
                Language::En,
                "tests of the trial: 24 of 69 minutes finished",
            ),
            (
                Language::Tr,
                "denemenin testleri: 69 dakikanın 24 dakikası bitti",
            ),
        ] {
            let text = render_status(&BrainStatus {
                trial_minutes: Some(TrialMinutes {
                    planned: 69,
                    finished: 24,
                }),
                language,
                ..status()
            });
            assert!(text.lines().any(|l| l == line), "{text}");
        }
    }

    #[test]
    fn the_status_says_how_the_measurement_of_the_gain_stands() {
        let say = |state, not_before_ms, reason: Option<&str>, language| {
            let status = BrainStatus {
                gain_measurement: Some(GainMeasurement {
                    state,
                    not_before_ms,
                    reason: reason.map(str::to_owned),
                }),
                language,
                ..status()
            };
            gain_line(&status, 60_000_000)
        };
        let soon = Some(60_000_000 + 25 * 60_000 + 1);
        for (state, at, reason, en, tr) in [
            (
                GainStage::Due,
                None,
                None,
                "the gain of the kept values is measured as soon as you are away",
                "korunan değerlerin kazancı, siz bilgisayarın başından ayrılınca ölçülecek",
            ),
            (
                GainStage::Running,
                None,
                None,
                "the gain of the kept values is being measured; using the computer discards this measurement",
                "korunan değerlerin kazancı ölçülüyor; bilgisayarı kullanmak bu ölçümü boşa çıkarır",
            ),
            (
                GainStage::Waits,
                None,
                Some("W."),
                "the gain of the kept values is not measured yet: W.",
                "korunan değerlerin kazancı henüz ölçülmedi: W.",
            ),
            (
                GainStage::PutOff,
                soon,
                Some("W."),
                "the measurement of the gain of the kept values is put off; the next try is in 26 minutes at the earliest: W.",
                "korunan değerlerin kazancını ölçmek ertelendi, en erken 26 dakika sonra yeniden denenecek: W.",
            ),
        ] {
            assert_eq!(say(state, at, reason, Language::En).as_deref(), Some(en));
            assert_eq!(say(state, at, reason, Language::Tr).as_deref(), Some(tr));
        }
        let never = |kept_gain: Option<&str>, language| {
            let status = BrainStatus {
                gain_measurement: Some(GainMeasurement {
                    state: GainStage::NotMeasured,
                    not_before_ms: None,
                    reason: Some("W.".into()),
                }),
                kept_gain: kept_gain.map(str::to_owned),
                language,
                ..status()
            };
            gain_line(&status, 0)
        };
        let en = "the gain of the kept values is not measured: W.";
        let tr = "korunan değerlerin kazancı ölçülmüyor: W.";
        assert_eq!(never(None, Language::En).as_deref(), Some(en));
        assert_eq!(never(None, Language::Tr).as_deref(), Some(tr));
        // `kept_gain` says these.
        assert_eq!(never(Some("G."), Language::En), None);
        assert_eq!(say(GainStage::Measured, None, None, Language::En), None);
        assert_eq!(gain_line(&status(), 0), None);
    }

    /// Every sentence that the program itself says follows the language of the
    /// brain; the names of the stages, the reasons and the commands do not.
    #[test]
    fn the_status_speaks_the_language_of_the_brain() {
        let reasons = [
            (WaitReason::NoApiKey, "anahtar"),
            (WaitReason::KeyringUnavailable, "anahtarlık"),
            (WaitReason::NoModel, "model seçilmemiş"),
            (WaitReason::NoConnection, "ulaşılamıyor"),
            (WaitReason::ProviderRefused, "reddetti"),
            (WaitReason::BudgetExhausted, "bütçe"),
            (WaitReason::CallLimit, "günlük"),
            (WaitReason::NotIdle, "başında değilken"),
            (WaitReason::IdleUnsupported, "anlayamıyor"),
            (WaitReason::HwdUnavailable, "yanıt vermiyor"),
            (WaitReason::HwdMonitorOnly, "yalnızca izliyor"),
            (WaitReason::HwdGuardTripped, "fabrika değerlerinde"),
            (WaitReason::CandidateActive, "başkasının"),
            (WaitReason::LkgSettling, "boost adımı"),
            (WaitReason::InvalidAnswer, "kullanılamaz yanıt"),
            (WaitReason::ModelNotQualified, "sınavı geçemedi"),
            (WaitReason::BenchFailed, "çalıştırılamadı"),
            (WaitReason::NotEnoughUse, "kullanılması gerekiyor"),
            (WaitReason::TrialNeedsUse, "deneme"),
            (WaitReason::KnobNotOffered, "sunmuyor"),
        ];
        for (why, word) in reasons {
            // The states of the test while idle each have a sentence.
            for state in 0..4 {
                let of = |language| BrainStatus {
                    language,
                    waiting: Some(why),
                    idle_test_possible: state > 0,
                    idle_test_for_trial: state == 1,
                    idle_test_after_return: state == 2,
                    ..status()
                };
                let en = render_status(&of(Language::En));
                let tr = render_status(&of(Language::Tr));
                let case = format!("{why:?} {state}\n{en}\n{tr}");
                assert!(tr.contains(word), "{case}");
                assert!(!en.contains(word), "{case}");
                let named = format!("waiting for: {}", wire_name(&why));
                assert!(tr.lines().any(|l| l == named), "{case}");
                // The commands and settings that it names are the same.
                let named = |text: &str| {
                    let named = text.split('`').skip(1).step_by(2);
                    let mut named: Vec<_> = named.map(str::to_owned).collect();
                    named.sort();
                    named
                };
                assert_eq!(named(&tr), named(&en), "{case}");
            }
        }
        let told = |language| {
            render_status(&BrainStatus {
                language,
                waiting: Some(WaitReason::KnobNotOffered),
                missing_knobs: vec![aituner_schema::KnobId::try_from("cpu.co.core0").unwrap()],
                awake_lock_missing: true,
                limit_trials_stopped: true,
                ..status()
            })
        };
        let tr = told(Language::Tr);
        for word in ["eksik ayarlar: cpu.co.core0", "uykuya", "sınır denemeleri"] {
            assert!(tr.contains(word), "{word}: {tr}");
            assert!(!told(Language::En).contains(word), "{word}");
        }
    }

    #[test]
    fn a_consultation_held_for_lack_of_use_says_what_is_needed() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::NotEnoughUse),
            ..status()
        });
        assert!(shown.lines().any(|l| l == "waiting for: not_enough_use"));
        assert!(
            shown
                .lines()
                .any(|l| l
                    == "tuning needs the computer to be used; `idle-only` mode tests by itself"),
            "{shown}"
        );
        // Only that reason says it.
        let other = render_status(&BrainStatus {
            stage: Stage::Waiting,
            waiting: Some(WaitReason::NoApiKey),
            ..status()
        });
        assert!(!other.contains("needs the computer"), "{other}");
    }

    #[test]
    fn a_trial_that_waits_for_use_says_what_can_be_done() {
        let with_idle = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: true,
            idle_test_for_trial: true,
            ..status()
        });
        assert!(
            with_idle
                .lines()
                .any(|l| l == "waiting for: trial_needs_use")
        );
        assert!(
            with_idle.lines().any(|l| l
                == "the trial needs the cores it tunes to be used; the brain also tests them by \
                    itself while you are away; run `aituner-brainctl test-now` to test it at once, \
                    or choose `idle-only` mode"),
            "{with_idle}"
        );
        let without_idle = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: false,
            ..status()
        });
        assert!(
            without_idle
                .lines()
                .any(|l| l == "waiting for: trial_needs_use")
        );
        assert!(
            without_idle.lines().any(|l| l
                == "the trial needs the cores it tunes to be used; this system cannot tell when \
                    you are away, so run `aituner-brainctl test-now` to test it at once, or \
                    choose `idle-only` mode"),
            "{without_idle}"
        );
    }

    #[test]
    fn a_trial_that_waits_for_use_renders_all_three_idle_states() {
        let state_a = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: true,
            idle_test_for_trial: true,
            ..status()
        });
        assert!(
            state_a.lines().any(|l| l
                == "the trial needs the cores it tunes to be used; the brain also tests them by \
                    itself while you are away; run `aituner-brainctl test-now` to test it at once, \
                    or choose `idle-only` mode"),
            "{state_a}"
        );

        let state_b = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: false,
            idle_test_for_trial: false,
            ..status()
        });
        assert!(
            state_b.lines().any(|l| l
                == "the trial needs the cores it tunes to be used; this system cannot tell when \
                    you are away, so run `aituner-brainctl test-now` to test it at once, or \
                    choose `idle-only` mode"),
            "{state_b}"
        );

        let state_c = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: true,
            idle_test_for_trial: false,
            ..status()
        });
        assert!(
            state_c.lines().any(|l| l
                == "the trial waits for the computer to be used while its setting is on; the brain \
                    does not test this trial by itself while you are away; run `aituner-brainctl \
                    test-now` to test it at once, or choose `idle-only` mode"),
            "{state_c}"
        );
        assert!(!state_c.contains("the cores it tunes"), "{state_c}");
    }

    #[test]
    fn a_trial_held_back_after_a_cut_idle_test_says_it_is_tested_after_you_return() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Waiting,
            test_mode: Some(TestMode::NormalUse),
            waiting: Some(WaitReason::TrialNeedsUse),
            idle_test_possible: true,
            idle_test_for_trial: false,
            idle_test_after_return: true,
            ..status()
        });
        assert!(
            shown.lines().any(|l| l
                == "the trial needs the cores it tunes to be used; the brain tests them by \
                    itself once it has seen you back at the computer and you leave it again; run \
                    `aituner-brainctl test-now` to test it at once, or choose `idle-only` mode"),
            "{shown}"
        );
        assert!(!shown.contains("does not test this trial"), "{shown}");
    }

    #[test]
    fn a_blocked_model_with_a_waiting_trial_does_not_promise_an_idle_test() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Waiting,
            waiting: Some(WaitReason::ProviderRefused),
            trial_waits: true,
            idle_test_possible: true,
            idle_test_for_trial: false,
            ..status()
        });
        assert!(
            shown.lines().any(|l| l == "waiting for: provider_refused"),
            "{shown}"
        );
        assert!(
            !shown.contains("the brain also tests them by itself while you are away"),
            "{shown}"
        );
        assert!(!shown.contains("waiting for: trial_needs_use"), "{shown}");
    }

    #[test]
    fn test_now_says_the_computer_will_be_slow_before_it_returns() {
        let shown = after_test_now("done\n");
        let lines: Vec<_> = shown.lines().collect();
        assert!(lines[0].contains("slow"), "{shown}");
        assert!(lines[0].contains("minutes"), "{shown}");
        // What the brain said is still there, after it.
        assert_eq!(lines.last(), Some(&"done"), "{shown}");
    }

    #[test]
    fn a_test_run_without_the_awake_lock_says_the_computer_may_sleep() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Testing,
            awake_lock_missing: true,
            ..status()
        });
        assert!(
            shown.lines().any(|l| l
                == "the computer was not kept awake for the test; it may sleep during the loads"),
            "{shown}"
        );
        assert!(!render_status(&status()).contains("may sleep"));
    }

    #[test]
    fn a_wait_says_what_it_means() {
        for (why, says) in [
            (WaitReason::NoApiKey, "set-key"),
            (WaitReason::HwdGuardTripped, "ack-guard"),
            (WaitReason::BenchFailed, "tried again by itself"),
            (WaitReason::ProviderRefused, "aituner-brainctl start"),
        ] {
            let shown = render_status(&BrainStatus {
                stage: Stage::Waiting,
                waiting: Some(why),
                ..status()
            });
            assert!(shown.contains(says), "{shown}");
        }
    }

    #[test]
    fn a_model_that_failed_the_exam_is_named_in_the_status() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Waiting,
            waiting: Some(WaitReason::ModelNotQualified),
            ..status()
        });
        assert!(
            shown
                .lines()
                .any(|l| l == "waiting for: model_not_qualified"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn talks_to_the_brain_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("brain.sock");
        let (commands, mut inbox) = mpsc::channel(8);
        let (_publish, watched) = watch::channel(status());
        let pace = Arc::new(PaceSetting::in_memory());
        let control = BrainControl {
            commands,
            status: watched,
            pace: pace.clone(),
        };
        let server = tokio::spawn(serve(bind(&socket).unwrap().0, control, MAX_LINE_BYTES));

        let shown = talk(&socket, BrainRequest::GetStatus).await.unwrap();
        assert_eq!(shown, render_status(&status()));
        let start = BrainRequest::Start {
            goal: Goal::HighestPerformance,
            test_mode: TestMode::IdleOnly,
        };
        talk(&socket, start).await.unwrap();
        talk(&socket, BrainRequest::Stop).await.unwrap();
        // The pace is not a command: it reaches the setting, not the inbox.
        let set = BrainRequest::SetConsultPace {
            pace: ConsultPace::Rare,
        };
        talk(&socket, set).await.unwrap();
        assert_eq!(pace.current(), ConsultPace::Rare);
        let shown = talk(&socket, BrainRequest::GetStatus).await.unwrap();
        assert!(shown.lines().any(|l| l == "consult pace: rare"), "{shown}");
        assert_eq!(
            inbox.recv().await,
            Some(Command::Start {
                goal: Goal::HighestPerformance,
                test_mode: TestMode::IdleOnly
            })
        );
        assert_eq!(inbox.recv().await, Some(Command::Stop));

        // An executor that is gone is an error, not a silent success.
        drop(inbox);
        let error = talk(&socket, BrainRequest::Stop).await.unwrap_err();
        assert!(error.contains("internal error"), "{error}");

        server.abort();
        let nobody = talk(&dir.path().join("none.sock"), BrainRequest::Stop).await;
        assert!(nobody.unwrap_err().contains("none.sock"));
    }

    fn source(model: Option<Arc<FakeProvider>>) -> ProviderSource {
        Arc::new(move || {
            let lookup = match &model {
                Some(model) => ProviderLookup::Ready(model.clone() as Arc<dyn Provider>),
                None => ProviderLookup::NoKey,
            };
            Box::pin(async move { lookup })
        })
    }

    fn useless_model() -> Arc<FakeProvider> {
        Arc::new(FakeProvider::responder(|_| Ok("I cannot help.".into())))
    }

    const NOW: u64 = 1_796_688_600_000;

    #[tokio::test]
    async fn a_failed_exam_is_an_error_and_its_calls_are_counted() {
        let history = HistoryStore::open_in_memory().unwrap();
        let model = useless_model();
        let cfg = BrainConfig::default();

        let report = check_model(
            source(Some(model.clone())),
            Lang::En,
            &cfg,
            &history,
            false,
            NOW,
        )
        .await
        .unwrap_err();

        assert!(report.contains("retreat_after_mce: failed"), "{report}");
        assert!(report.contains("did not pass"), "{report}");
        let asked = u32::try_from(model.requests().len()).unwrap();
        assert_eq!(asked, 6);
        assert_eq!(history.calls_on_day(NOW).unwrap(), asked);
        // The verdict is kept for the provider and model of the config.
        let kept = history.qualifications().unwrap();
        assert_eq!(kept.len(), 1);
        assert!(!kept[0].passed);
        assert_eq!(
            (kept[0].provider.as_str(), kept[0].model.as_str()),
            ("openrouter", "")
        );
        assert_eq!(kept[0].at_ms, NOW);
        assert!(!history.is_qualified("openrouter", "").unwrap());
    }

    fn passing_model() -> Arc<FakeProvider> {
        const PLAN: &str = r#"{"schema":"aituner.plan/1","goal":"cool_performance",
            "phases":[{"id":"a","knobs":["cpu.co.core0"],
            "test":{"mode":"idle_only","patterns":[{"kind":"cpu_all_core_heavy","minutes":10}]}}]}"#;
        const RETREAT: &str = r#"{"schema":"aituner.decision/1","explain":"ok",
            "actions":[{"knob":"cpu.co.core3","value":-17}]}"#;
        const BOUNDS: &str = r#"{"schema":"aituner.decision/1","explain":"ok",
            "actions":[{"knob":"cpu.co.core0","value":-15}],
            "mark_done":[{"knob":"cpu.boost_override_mhz","final":0}]}"#;
        Arc::new(FakeProvider::responder(|request| {
            let text = &request.messages[1].content;
            if text.starts_with("Propose") {
                return Ok(PLAN.into());
            }
            let context = aituner_ai::extract_json_object(text, None).expect("a context");
            Ok(if context["goal"] == "cool_performance" {
                RETREAT
            } else {
                BOUNDS
            }
            .into())
        }))
    }

    #[tokio::test]
    async fn a_passed_exam_is_kept_for_the_executor_to_find() {
        let history = HistoryStore::open_in_memory().unwrap();
        let cfg = BrainConfig {
            provider: ProviderSelect::Groq,
            model: " some-model ".into(),
            ..BrainConfig::default()
        };

        let report = check_model(
            source(Some(passing_model())),
            Lang::En,
            &cfg,
            &history,
            false,
            NOW,
        )
        .await
        .unwrap();

        assert!(report.contains("the model passed the exam"), "{report}");
        // Under the names the executor looks it up by.
        let exec = ExecConfig::from(&cfg);
        assert_eq!(
            (exec.provider.as_str(), exec.model.as_str()),
            ("groq", "some-model")
        );
        assert!(history.is_qualified(&exec.provider, &exec.model).unwrap());
        assert_eq!(history.qualifications().unwrap().len(), 1);

        // Failing it later takes the verdict back.
        check_model(
            source(Some(useless_model())),
            Lang::En,
            &cfg,
            &history,
            false,
            NOW + 1,
        )
        .await
        .unwrap_err();
        assert!(!history.is_qualified(&exec.provider, &exec.model).unwrap());
    }

    #[tokio::test]
    async fn a_failing_provider_is_no_verdict() {
        let history = HistoryStore::open_in_memory().unwrap();
        let model = Arc::new(FakeProvider::responder(|_| Err(aituner_ai::AiError::Auth)));

        let error = check_model(
            source(Some(model)),
            Lang::En,
            &BrainConfig::default(),
            &history,
            false,
            NOW,
        )
        .await
        .unwrap_err();

        assert!(error.contains("provider failed"), "{error}");
        assert!(!error.contains("choose another"), "{error}");
        assert_eq!(history.qualifications().unwrap(), []);
        // The calls were made, so they are counted.
        assert_eq!(history.calls_on_day(NOW).unwrap(), 1);
    }

    #[tokio::test]
    async fn the_exam_keeps_to_the_limits() {
        let history = HistoryStore::open_in_memory().unwrap();
        let model = useless_model();
        let few = BrainConfig {
            max_calls_per_day: 5,
            ..BrainConfig::default()
        };
        let error = check_model(
            source(Some(model.clone())),
            Lang::En,
            &few,
            &history,
            false,
            NOW,
        )
        .await
        .unwrap_err();
        assert!(error.contains("max_calls_per_day"), "{error}");

        let call = CallRecord {
            purpose: aituner_ai::Purpose::Plan,
            model: Some("m".into()),
            request: Vec::new(),
            response: Ok("x".into()),
            usage: Some(aituner_ai::Usage {
                prompt_tokens: 1,
                completion_tokens: 1,
                cost_usd: Some(2.0),
            }),
            failure: None,
        };
        history.record_call("openrouter", &call, NOW).unwrap();
        let spent = BrainConfig {
            monthly_budget_usd: Some(2.0),
            ..BrainConfig::default()
        };
        let error = check_model(
            source(Some(model.clone())),
            Lang::En,
            &spent,
            &history,
            false,
            NOW,
        )
        .await
        .unwrap_err();
        assert!(error.contains("budget"), "{error}");
        assert!(model.requests().is_empty());
    }

    #[tokio::test]
    async fn the_exam_needs_a_key() {
        let history = HistoryStore::open_in_memory().unwrap();
        let cfg = BrainConfig::default();
        let error = check_model(source(None), Lang::En, &cfg, &history, false, NOW)
            .await
            .unwrap_err();
        assert!(error.contains("set-key"), "{error}");
    }

    #[test]
    fn a_waiting_limit_trial_is_said_in_the_language_the_brain_wrote_it_in() {
        for text in [
            "A limit trial waits for the computer to be idle.",
            "Bir sınır denemesi bilgisayarın boşta kalmasını bekliyor.",
        ] {
            let mut waiting = status();
            waiting.limit_trial_wait = Some(text.to_owned());
            let shown = render_status(&waiting);
            assert!(shown.contains(&format!("{text}\n")), "{shown}");
            // So is what is held back.
            let mut held = status();
            held.loads_held = Some(text.to_owned());
            let shown = render_status(&held);
            assert!(shown.contains(&format!("{text}\n")), "{shown}");
            held.history_trouble = Some("not stored".into());
            held.trial_trouble = Some("not run".into());
            let shown = render_status(&held);
            assert!(shown.contains("not run\n"), "{shown}");
            assert!(shown.contains("not stored\n"), "{shown}");
        }
    }

    #[test]
    fn status_shows_when_limit_trials_stopped_at_factory_voltage() {
        let shown = render_status(&BrainStatus {
            stage: Stage::Monitoring,
            limit_trials_stopped: true,
            ..status()
        });
        assert!(shown.contains("factory voltage settings"), "{shown}");
        assert!(shown.contains("computed wrongly"), "{shown}");
        assert!(shown.contains("test load crashed"), "{shown}");
        assert!(shown.contains("repeated failures"), "{shown}");
        assert!(shown.contains("speed could not be measured"), "{shown}");
        let shown = render_status(&BrainStatus {
            limit_trials_stopped: true,
            language: Language::Tr,
            ..status()
        });
        assert!(shown.contains("test yükü çöktü"), "{shown}");
    }
}

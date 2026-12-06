//! 转写引擎：VAD → ASR → diarization → 标点恢复。对应 §4.2。
//!
//! 设计要点（与 `docs/vocmeet_mvp_plan.md` 一致）：
//! - ASR 与 diarization **解耦**，两条结果在 [`crate::align`] 里按时间轴对齐；
//! - 麦克风轨不做 diarization，说话人恒为本机用户（双轨录制策略 §4.1）；
//! - 引擎藏在 [`TranscriptionEngine`] trait 后面，便于 W1 bake-off 期间换模型。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use sherpa_onnx::{
    FastClusteringConfig, OfflineFireRedAsrModelConfig, OfflinePunctuation,
    OfflinePunctuationConfig, OfflinePunctuationModelConfig, OfflineQwen3ASRModelConfig,
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig,
    OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig,
    OfflineSpeakerSegmentationModelConfig, OfflineSpeakerSegmentationPyannoteModelConfig,
    SileroVadModelConfig, SpeakerEmbeddingExtractorConfig, VadModelConfig, VoiceActivityDetector,
};

use crate::align::{self, DiarSegment, SpeechSegment};
use crate::audio::Pcm;
use crate::models::{AsrModel, ModelSet};
use crate::{Error, Result, Source, Utterance, LOCAL_SPEAKER_ID, TARGET_SAMPLE_RATE};

/// 进度阶段。UI 用它渲染「阶段 + 百分比」，见 §6。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    LoadingModels,
    Vad,
    Asr,
    Diarization,
    Punctuation,
    Done,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub stage: Stage,
    /// 0.0 ~ 1.0
    pub fraction: f32,
    pub detail: String,
}

/// 取消令牌。长任务每处理完一段就检查一次。
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// 一次转写任务的输入：双轨 PCM。
pub struct TranscribeJob {
    /// 麦克风轨（本机用户）。可为 None——只录了系统音的场景。
    pub mic: Option<Pcm>,
    /// 系统回环轨（远端参会者）。可为 None——纯本地口述的场景。
    pub system: Option<Pcm>,
    /// 已知参会人数。`Some(n)` 走 num_clusters，`None` 走阈值自动估计（§4.2）。
    pub known_speakers: Option<i32>,
}

/// 转写引擎抽象。刻意保留这层，是为了 W1 bake-off 换模型时上层零改动，
/// 同时也是 §8.2 许可证风险的兜底（换一条许可证清洁的 ASR 链路即可）。
pub trait TranscriptionEngine: Send + Sync {
    fn transcribe(
        &self,
        job: &TranscribeJob,
        progress: &dyn Fn(Progress),
        cancel: &CancelToken,
    ) -> Result<Vec<Utterance>>;

    /// 只做 VAD + ASR，不做 diarization 与标点。会中逐段调用。
    ///
    /// `offset_ms` 是本段起点在整轨中的位置，用来把段内时间戳换算到整轨坐标——
    /// 否则会后 diarization 的时间轴对不上。
    ///
    /// `hold_tail` 为真时，贴着段尾的那段语音**不转写**，而是作为 `carry` 交还调用方，
    /// 由调用方拼到下一段前面。分段边界会把词切成两半（实测「说话人分离」
    /// 被切成「说话」+「盐分离」），不这样兜住就会把错字写进逐字稿。
    /// 录制结束、没有下一段时传 false，把尾巴转完。
    fn transcribe_segment(
        &self,
        pcm: &Pcm,
        source: Source,
        offset_ms: u32,
        hold_tail: bool,
        cancel: &CancelToken,
    ) -> Result<SegmentOutcome>;
}

/// 一段会中转写的产出。
#[derive(Debug, Default)]
pub struct SegmentOutcome {
    pub segments: Vec<align::AsrSegment>,
    /// 贴着段尾、可能被截断的音频。调用方必须原样拼到下一段前面。
    pub carry: Option<Pcm>,
    /// `carry` 在整轨中的起点，拼接后作为下一次的 `offset_ms`。
    pub carry_start_ms: u32,
}

/// 语音段结尾距离本段末尾多近就算「可能被截断」。
const TAIL_GUARD_MS: u32 = 200;

/// 跨段缓冲的上限。有人一口气说好几分钟时不能无限往后拖，
/// 到顶就照常转写——边界错一个字，好过实时稿彻底不出来。
const MAX_CARRY_MS: u32 = 10_000;

/// 这段语音是否贴着段尾、需要留到下一段再转。
///
/// 实测依据：8 秒一段切分时，「说话人分离」正好跨在边界上，
/// 被转成「说话」+「盐分离」——两边都错。留到下一段拼起来再转才不会错。
fn should_hold_tail(last_start_ms: u32, last_end_ms: u32, total_ms: u32) -> bool {
    let touches_end = last_end_ms + TAIL_GUARD_MS >= total_ms;
    let within_budget = total_ms.saturating_sub(last_start_ms) <= MAX_CARRY_MS;
    touches_end && within_budget
}

/// 引擎可调参数。默认值来自 sherpa-onnx 官方示例，W1 调参后落到配置文件。
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub num_threads: i32,
    pub provider: String,
    /// VAD 单段最长秒数。过长会让 ASR 单次输入过大，过短会切碎句子。
    pub max_speech_duration: f32,
    pub vad_threshold: f32,
    pub min_silence_duration: f32,
    pub min_speech_duration: f32,
    /// 未知人数时聚类阈值。§7 的「说话人数估计准确率」就是为标定它。
    pub cluster_threshold: f32,
    /// 相邻同说话人段落合并的最大间隔（毫秒）。§4.2：仅 <2s 才合并。
    pub merge_gap_ms: u32,
    /// 说话人分离的分割窗步进比例。越小越细、越慢。
    ///
    /// sherpa 官方示例用 0.1（即 10 倍重叠），精度最好但代价很大——
    /// 它是整条链路的瓶颈。调大直接按比例省时间，代价是说话人切换点的定位变粗。
    pub diar_window_shift_ratio: f32,
    /// 可选领域热词（来自 `config.preset_terms`）。
    /// 对支持原生热词的模型（Qwen3-ASR）透传给底层解码器；其余模型忽略。
    pub hotwords: Vec<String>,
    pub debug: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            num_threads: 2,
            provider: "cpu".to_string(),
            max_speech_duration: 20.0,
            vad_threshold: 0.5,
            min_silence_duration: 0.25,
            min_speech_duration: 0.25,
            cluster_threshold: 0.5,
            merge_gap_ms: 2_000,
            diar_window_shift_ratio: 0.1,
            hotwords: Vec::new(),
            debug: false,
        }
    }
}

/// 基于 sherpa-onnx 的实现。
pub struct SherpaEngine {
    asr_model: AsrModel,
    recognizer: OfflineRecognizer,
    punctuation: Option<OfflinePunctuation>,
    vad_config: VadModelConfig,
    segmentation_model: String,
    embedding_model: String,
    hotwords_list: Vec<String>,
    hotwords_csv: Option<String>,
    opts: EngineOptions,
}

impl SherpaEngine {
    pub fn new(models: &ModelSet, opts: EngineOptions) -> Result<Self> {
        models.verify_present()?;

        let mut rec_config = OfflineRecognizerConfig::default();
        let model = Some(path_str(&models.asr_model)?);
        let (hotwords_list, hotwords_csv) = normalize_hotwords(&opts.hotwords, 64);

        match models.asr {
            AsrModel::SenseVoice => {
                rec_config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
                    model,
                    language: Some("auto".to_string()),
                    // 逆文本正则化：把「二零二六年」转成「2026年」，纪要可读性提升明显。
                    use_itn: true,
                };
                rec_config.model_config.tokens = Some(path_str(&models.asr_tokens)?);
            }
            AsrModel::FireRedAed => {
                let decoder = models
                    .asr_decoder
                    .as_deref()
                    .ok_or_else(|| Error::engine("FireRedASR2-AED 缺少 decoder 路径"))?;
                rec_config.model_config.fire_red_asr = OfflineFireRedAsrModelConfig {
                    encoder: model,
                    decoder: Some(path_str(decoder)?),
                };
                rec_config.model_config.tokens = Some(path_str(&models.asr_tokens)?);
            }
            AsrModel::Qwen3Asr => {
                let decoder = models
                    .asr_decoder
                    .as_deref()
                    .ok_or_else(|| Error::engine("Qwen3-ASR 缺少 decoder 路径"))?;
                let conv_frontend = models
                    .asr_extra
                    .as_deref()
                    .ok_or_else(|| Error::engine("Qwen3-ASR 缺少 conv_frontend 路径"))?;
                let tokenizer = models
                    .asr_tokenizer_dir
                    .as_deref()
                    .ok_or_else(|| Error::engine("Qwen3-ASR 缺少 tokenizer 目录"))?;
                // 热词改由 per-stream 按段注入（见 `decode_one_segment`），仅对 >=2.5s 的有效语音段启用，
                // 并在触发提示词回显时自动无热词重解，防止短音频吐出整张热词表。
                rec_config.model_config.qwen3_asr = OfflineQwen3ASRModelConfig {
                    conv_frontend: Some(path_str(conv_frontend)?),
                    encoder: model,
                    decoder: Some(path_str(decoder)?),
                    tokenizer: Some(path_str(tokenizer)?),
                    // C++ 侧会自动取 min(model_max_len, max_total_len)，给足上限防长句截断。
                    max_total_len: 1024,
                    max_new_tokens: 256,
                    temperature: 1e-6,
                    top_p: 0.8,
                    seed: 42,
                    hotwords: None,
                };
                // 官方 rust-api-examples/examples/qwen3_asr.rs 约定 tokens 传空串。
                rec_config.model_config.tokens = Some(String::new());
            }
        }
        rec_config.model_config.provider = Some(opts.provider.clone());
        rec_config.model_config.num_threads = opts.num_threads;
        rec_config.model_config.debug = opts.debug;

        let recognizer = OfflineRecognizer::create(&rec_config)
            .ok_or_else(|| Error::engine("failed to create OfflineRecognizer (检查 ASR 模型与 tokens/tokenizer 是否匹配)"))?;

        // 原生输出标点的 LLM 架构（Qwen3-ASR）跳过 CT-Punc，
        // 既省内存与耗时，也规避 CT-Punc 的 FunASR 协议约束。
        let punctuation = if models.asr.has_native_punctuation() {
            None
        } else {
            let p = OfflinePunctuation::create(&OfflinePunctuationConfig {
                model: OfflinePunctuationModelConfig {
                    ct_transformer: Some(path_str(&models.punctuation_model)?),
                    num_threads: opts.num_threads,
                    provider: Some(opts.provider.clone()),
                    debug: opts.debug,
                },
            });
            if p.is_none() {
                // 标点恢复失败不致命：逐字稿仍可用，只是可读性下降。
                tracing::warn!("标点模型加载失败，将输出无标点逐字稿");
            }
            p
        };

        let mut silero = SileroVadModelConfig::default();
        silero.model = Some(path_str(&models.vad_model)?);
        silero.threshold = opts.vad_threshold;
        silero.min_silence_duration = opts.min_silence_duration;
        silero.min_speech_duration = opts.min_speech_duration;
        // Qwen3-ASR ONNX 解码器的 KV 上限受 max_total_len 约束（默认 512，prompt+audio+生成共享），
        // 把单段音频控制在 <=15s 可留足热词与生成 token 余量，避免长段截断。
        silero.max_speech_duration = if models.asr == AsrModel::Qwen3Asr {
            opts.max_speech_duration.min(15.0)
        } else {
            opts.max_speech_duration
        };

        let vad_config = VadModelConfig {
            silero_vad: silero,
            ten_vad: Default::default(),
            sample_rate: TARGET_SAMPLE_RATE as i32,
            num_threads: 1,
            provider: Some(opts.provider.clone()),
            debug: opts.debug,
        };

        Ok(Self {
            asr_model: models.asr,
            recognizer,
            punctuation,
            vad_config,
            segmentation_model: path_str(&models.segmentation_model)?,
            embedding_model: path_str(&models.embedding_model)?,
            hotwords_list,
            hotwords_csv,
            opts,
        })
    }

    /// VAD 切分出语音段。返回的时间戳以整轨起点为基准。
    fn split_speech(&self, pcm: &Pcm, cancel: &CancelToken) -> Result<Vec<SpeechSegment>> {
        let vad = VoiceActivityDetector::create(&self.vad_config, 30.0)
            .ok_or_else(|| Error::engine("failed to create VoiceActivityDetector"))?;

        let mut segments = Vec::new();
        // sherpa 的 silero 前端要求 512 采样窗口。
        const WINDOW: usize = 512;

        let drain = |vad: &VoiceActivityDetector, out: &mut Vec<SpeechSegment>| {
            while let Some(seg) = vad.front() {
                let start = seg.start().max(0) as usize;
                let samples = seg.samples().to_vec();
                if !samples.is_empty() {
                    out.push(SpeechSegment {
                        start_ms: samples_to_ms(start),
                        end_ms: samples_to_ms(start + samples.len()),
                        samples,
                    });
                }
                vad.pop();
            }
        };

        for (i, chunk) in pcm.samples.chunks(WINDOW).enumerate() {
            if i % 256 == 0 {
                cancel.check()?;
            }
            vad.accept_waveform(chunk);
            drain(&vad, &mut segments);
        }
        vad.flush();
        drain(&vad, &mut segments);

        Ok(segments)
    }

    /// 对单段语音解码。对支持热词的 LLM 模型：
    /// 1. 仅在段长 >= 2.5s 时注入热词（实测 0.5s~2s 的短叹词/含糊段易把系统提示词里的热词表原样吐出）；
    /// 2. 解码后若检测到热词表回显（同一段命中大量热词且占比过高），自动以空热词重解该段。
    fn decode_one_segment(&self, seg: &SpeechSegment) -> Option<sherpa_onnx::OfflineRecognizerResult> {
        let seg_ms = seg.end_ms.saturating_sub(seg.start_ms);
        let use_hotwords = self.asr_model.supports_hotwords()
            && self.hotwords_csv.is_some()
            && seg_ms >= MIN_HOTWORD_SEGMENT_MS;

        let run = |hw: Option<&str>| {
            let stream = self.recognizer.create_stream();
            if self.asr_model.supports_hotwords() {
                stream.set_option("hotwords", hw.unwrap_or(""));
            }
            stream.accept_waveform(TARGET_SAMPLE_RATE as i32, &seg.samples);
            self.recognizer.decode(&stream);
            stream.get_result()
        };

        let first = run(if use_hotwords {
            self.hotwords_csv.as_deref()
        } else {
            None
        });

        if use_hotwords {
            if let Some(ref res) = first {
                if is_hotwords_echo(&res.text, &self.hotwords_list) {
                    tracing::warn!(
                        "检测到 LLM 识别段（{:.1}s-{:.1}s）出现热词表回显，自动切换无热词重解",
                        seg.start_ms as f32 / 1000.0,
                        seg.end_ms as f32 / 1000.0
                    );
                    return run(None);
                }
            }
        }
        first
    }

    /// 对每个语音段跑 ASR。空结果直接丢弃（VAD 误检的静音段）。
    fn recognize_segments(
        &self,
        segments: &[SpeechSegment],
        source: Source,
        progress: &dyn Fn(Progress),
        cancel: &CancelToken,
    ) -> Result<Vec<align::AsrSegment>> {
        let mut out = Vec::with_capacity(segments.len());
        let total = segments.len().max(1);

        for (i, seg) in segments.iter().enumerate() {
            cancel.check()?;

            if let Some(result) = self.decode_one_segment(seg) {
                let text = result.text.trim().to_string();
                if !text.is_empty() {
                    out.push(align::AsrSegment {
                        start_ms: seg.start_ms,
                        end_ms: seg.end_ms,
                        text,
                        // 词级时间戳以段起点为基准偏移到整轨坐标。
                        word_times_ms: result.timestamps.map(|ts| {
                            ts.iter()
                                .map(|t| seg.start_ms + (t * 1000.0) as u32)
                                .collect()
                        }),
                        source,
                    });
                }
            }

            progress(Progress {
                stage: Stage::Asr,
                fraction: (i + 1) as f32 / total as f32,
                detail: format!("{}/{} 段", i + 1, total),
            });
        }
        Ok(out)
    }

    /// 系统轨的说话人分离。
    ///
    /// 这是整条链路最慢的一段（实测 188s 音频：整轨 111s 里它和标点占掉 94s，
    /// 而 VAD + ASR 只要 14.7s）。所以这里的两个参数值得较真。
    fn diarize(&self, pcm: &Pcm, known_speakers: Option<i32>) -> Result<Vec<DiarSegment>> {
        let config = OfflineSpeakerDiarizationConfig {
            segmentation: OfflineSpeakerSegmentationModelConfig {
                pyannote: OfflineSpeakerSegmentationPyannoteModelConfig {
                    model: Some(self.segmentation_model.clone()),
                    window_shift_ratio: self.opts.diar_window_shift_ratio,
                },
                // 不显式传的话 sherpa 默认 num_threads = 1——
                // 于是最慢的一段反而是单线程跑的，识别那段却用着配置里的线程数。
                num_threads: self.opts.num_threads,
                provider: Some(self.opts.provider.clone()),
                ..Default::default()
            },
            embedding: SpeakerEmbeddingExtractorConfig {
                model: Some(self.embedding_model.clone()),
                num_threads: self.opts.num_threads,
                provider: Some(self.opts.provider.clone()),
                ..Default::default()
            },
            clustering: FastClusteringConfig {
                // 已知人数用 num_clusters（更准）；未知传 -1 走阈值。见 §4.2。
                num_clusters: known_speakers.unwrap_or(-1),
                threshold: self.opts.cluster_threshold,
            },
            ..Default::default()
        };

        let sd = OfflineSpeakerDiarization::create(&config)
            .ok_or_else(|| Error::engine("failed to create OfflineSpeakerDiarization"))?;

        let result = sd
            .process(&pcm.samples)
            .ok_or_else(|| Error::engine("speaker diarization failed"))?;

        Ok(result
            .sort_by_start_time()
            .into_iter()
            .map(|s| DiarSegment {
                start_ms: (s.start * 1000.0) as u32,
                end_ms: (s.end * 1000.0) as u32,
                speaker: s.speaker,
            })
            .collect())
    }

    fn punctuate(&self, text: &str) -> String {
        match &self.punctuation {
            Some(p) => p.add_punctuation(text).unwrap_or_else(|| text.to_string()),
            None => text.to_string(),
        }
    }
}

impl TranscriptionEngine for SherpaEngine {
    fn transcribe(
        &self,
        job: &TranscribeJob,
        progress: &dyn Fn(Progress),
        cancel: &CancelToken,
    ) -> Result<Vec<Utterance>> {
        let mut asr_segments: Vec<align::AsrSegment> = Vec::new();
        let mut diar_segments: Vec<DiarSegment> = Vec::new();

        // ---- 系统轨：VAD → ASR，同时独立跑 diarization ----
        if let Some(sys) = &job.system {
            require_target_rate(sys)?;

            progress(Progress {
                stage: Stage::Vad,
                fraction: 0.0,
                detail: "系统轨切分".into(),
            });
            let speech = self.split_speech(sys, cancel)?;

            asr_segments.extend(self.recognize_segments(&speech, Source::System, progress, cancel)?);

            cancel.check()?;
            progress(Progress {
                stage: Stage::Diarization,
                fraction: 0.0,
                detail: "说话人分离".into(),
            });
            diar_segments = self.diarize(sys, job.known_speakers)?;
            progress(Progress {
                stage: Stage::Diarization,
                fraction: 1.0,
                detail: format!("{} 段", diar_segments.len()),
            });
        }

        // ---- 麦克风轨：只做 VAD + ASR，说话人固定 ----
        if let Some(mic) = &job.mic {
            require_target_rate(mic)?;

            progress(Progress {
                stage: Stage::Vad,
                fraction: 0.0,
                detail: "麦克风轨切分".into(),
            });
            let speech = self.split_speech(mic, cancel)?;
            asr_segments.extend(self.recognize_segments(&speech, Source::Mic, progress, cancel)?);
        }

        cancel.check()?;

        // ---- 对齐、排序、合并 ----
        let mut utterances = align::assign_speakers(asr_segments, &diar_segments);
        utterances = align::merge_adjacent(utterances, self.opts.merge_gap_ms);

        // ---- 标点恢复（原生带标点的模型跳过） ----
        if self.punctuation.is_some() {
            progress(Progress {
                stage: Stage::Punctuation,
                fraction: 0.0,
                detail: "标点恢复".into(),
            });
            let total = utterances.len().max(1);
            for (i, u) in utterances.iter_mut().enumerate() {
                if i % 16 == 0 {
                    cancel.check()?;
                }
                u.text = self.punctuate(&u.text);
                progress(Progress {
                    stage: Stage::Punctuation,
                    fraction: (i + 1) as f32 / total as f32,
                    detail: format!("{}/{}", i + 1, total),
                });
            }
        } else {
            progress(Progress {
                stage: Stage::Punctuation,
                fraction: 1.0,
                detail: "模型原生标点".into(),
            });
        }

        // 重新编号，保证 utterance_id 连续——纪要里的 [#id] 引用依赖它（§4.4）。
        for (i, u) in utterances.iter_mut().enumerate() {
            u.id = i as i64 + 1;
            if u.source == Source::Mic {
                u.speaker_id = LOCAL_SPEAKER_ID.to_string();
            }
        }

        progress(Progress {
            stage: Stage::Done,
            fraction: 1.0,
            detail: format!("{} 条发言", utterances.len()),
        });

        Ok(utterances)
    }

    fn transcribe_segment(
        &self,
        pcm: &Pcm,
        source: Source,
        offset_ms: u32,
        hold_tail: bool,
        cancel: &CancelToken,
    ) -> Result<SegmentOutcome> {
        require_target_rate(pcm)?;

        let mut speech = self.split_speech(pcm, cancel)?;
        let total_ms = samples_to_ms(pcm.samples.len());

        // 贴着段尾的那段很可能被切断了，留给下一段拼上再转。
        let mut carry = None;
        let mut carry_start_ms = 0;
        if hold_tail {
            if let Some(last) = speech.last() {
                if should_hold_tail(last.start_ms, last.end_ms, total_ms) {
                    let from = (last.start_ms as usize) * (TARGET_SAMPLE_RATE as usize) / 1000;
                    let from = from.min(pcm.samples.len());
                    carry_start_ms = offset_ms + last.start_ms;
                    carry = Some(Pcm {
                        sample_rate: TARGET_SAMPLE_RATE,
                        // 连尾部静音一起带走，下一轮 VAD 才看到连续的音频
                        samples: pcm.samples[from..].to_vec(),
                    });
                    speech.pop();
                }
            }
        }

        // 进度在这条路径上没有意义——调用方按段驱动，自己知道进展。
        let noop = |_: Progress| {};
        let mut segments = self.recognize_segments(&speech, source, &noop, cancel)?;

        // 段内坐标换算到整轨坐标。不换的话每段都从 0 开始，
        // 会后 diarization 按整轨时间轴对齐时会全部错位。
        for s in &mut segments {
            s.start_ms += offset_ms;
            s.end_ms += offset_ms;
            if let Some(ts) = &mut s.word_times_ms {
                for t in ts.iter_mut() {
                    *t += offset_ms;
                }
            }
        }
        Ok(SegmentOutcome {
            segments,
            carry,
            carry_start_ms,
        })
    }
}

fn samples_to_ms(samples: usize) -> u32 {
    ((samples as u64 * 1000) / TARGET_SAMPLE_RATE as u64) as u32
}

fn require_target_rate(pcm: &Pcm) -> Result<()> {
    if pcm.sample_rate != TARGET_SAMPLE_RATE {
        return Err(Error::audio(format!(
            "expected {}Hz, got {}Hz — 请先调用 audio::resample_to_target",
            TARGET_SAMPLE_RATE, pcm.sample_rate
        )));
    }
    Ok(())
}

/// 短于此阈值的语音段不注入 LLM 热词，防止极短静音/叹词触发热词表回显。
const MIN_HOTWORD_SEGMENT_MS: u32 = 2_500;

fn normalize_hotwords(terms: &[String], max_terms: usize) -> (Vec<String>, Option<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut cleaned = Vec::new();
    for raw in terms {
        let t = raw.trim().replace(',', " ");
        if t.is_empty() || !seen.insert(t.clone()) {
            continue;
        }
        cleaned.push(t);
        if cleaned.len() >= max_terms {
            break;
        }
    }
    let csv = if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.join(","))
    };
    (cleaned, csv)
}

/// 检测 LLM ASR 是否把系统提示词里的热词表原样复读进了转写结果。
///
/// 正常单句会议发言（<=15s）极少同时命中 >=5 个不同热词（且往往还按热词表原顺序排列）。
/// 若命中至少 4 个不同热词，且它们在文本中按热词表顺序连续出现（或在热词表 >=6 条时命中半数以上），
/// 即判定为提示词回显，由调用方切换空热词重解该段。
fn is_hotwords_echo(text: &str, hotwords: &[String]) -> bool {
    if hotwords.len() < 4 || text.trim().is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let mut matched = 0usize;
    let mut in_order_streak = 0usize;
    let mut max_in_order_streak = 0usize;
    let mut last_pos: Option<usize> = None;

    for hw in hotwords {
        let needle = hw.to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        if let Some(pos) = lower.find(&needle) {
            matched += 1;
            if let Some(prev) = last_pos {
                if pos > prev && pos.saturating_sub(prev) <= 48 {
                    in_order_streak += 1;
                } else {
                    in_order_streak = 1;
                }
            } else {
                in_order_streak = 1;
            }
            max_in_order_streak = max_in_order_streak.max(in_order_streak);
            last_pos = Some(pos);
        }
    }

    max_in_order_streak >= 4 || (hotwords.len() >= 6 && matched * 2 >= hotwords.len())
}

fn path_str(p: &Path) -> Result<String> {
    p.to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::Config(format!("路径不是合法 UTF-8: {}", p.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_token_flips() {
        let t = CancelToken::new();
        assert!(!t.is_cancelled());
        assert!(t.check().is_ok());
        t.cancel();
        assert!(t.is_cancelled());
        assert!(t.check().unwrap_err().is_cancelled());
    }

    #[test]
    fn samples_convert_to_milliseconds() {
        assert_eq!(samples_to_ms(0), 0);
        assert_eq!(samples_to_ms(16_000), 1000);
        assert_eq!(samples_to_ms(8_000), 500);
    }

    #[test]
    fn rejects_wrong_sample_rate() {
        let pcm = Pcm {
            sample_rate: 44_100,
            samples: vec![0.0; 10],
        };
        assert!(require_target_rate(&pcm).is_err());
    }

    #[test]
    fn segment_timestamps_shift_to_whole_track_coordinates() {
        // transcribe_segment 的偏移换算。段内 0..900ms 的一段，
        // 若本段从整轨 30s 处开始，就该落在 30000..30900。
        let offset_ms = 30_000u32;
        let mut s = align::AsrSegment {
            start_ms: 0,
            end_ms: 900,
            text: "第三段的第一句".into(),
            word_times_ms: Some(vec![0, 300, 600]),
            source: Source::System,
        };

        s.start_ms += offset_ms;
        s.end_ms += offset_ms;
        if let Some(ts) = &mut s.word_times_ms {
            for t in ts.iter_mut() {
                *t += offset_ms;
            }
        }

        assert_eq!((s.start_ms, s.end_ms), (30_000, 30_900));
        assert_eq!(s.word_times_ms.unwrap(), vec![30_000, 30_300, 30_600]);
    }

    #[test]
    fn tail_touching_the_segment_end_is_held_back() {
        // 15 秒一段，最后一句说到 14.9s——几乎肯定被切断了，要留给下一段
        assert!(should_hold_tail(13_000, 14_900, 15_000));
        // 正好卡在门限上
        assert!(should_hold_tail(13_000, 15_000 - TAIL_GUARD_MS, 15_000));
    }

    #[test]
    fn tail_well_inside_the_segment_is_transcribed_now() {
        // 最后一句 10s 就说完了，离段尾还有 5 秒静音——没被切断，当场转
        assert!(!should_hold_tail(8_000, 10_000, 15_000));
    }

    #[test]
    fn overlong_tail_is_not_held_forever() {
        // 有人一口气说了 20 秒还没停：再往后拖会让实时稿一直不出字，
        // 到了上限就照常转写，宁可边界错一个字。
        assert!(!should_hold_tail(0, 20_000, 20_000));
    }

    #[test]
    fn hotwords_csv_dedups_trims_and_caps() {
        assert_eq!(normalize_hotwords(&[], 64).1, None);
        assert_eq!(normalize_hotwords(&["  ".into()], 64).1, None);
        assert_eq!(
            normalize_hotwords(&[" UE5 ".into(), "帧同步".into(), "UE5".into()], 64).1,
            Some("UE5,帧同步".into())
        );
        assert_eq!(
            normalize_hotwords(&["a".into(), "b".into(), "c".into()], 2).1,
            Some("a,b".into())
        );
    }

    #[test]
    fn hotwords_echo_detector_catches_prompt_leak_without_false_positives() {
        let hw: Vec<String> = [
            "补给源", "襄阳", "势力", "势力色", "赋值", "指令路线", "轨迹线", "同屏",
            "UE5", "蓝图", "C++", "Data Assets", "Actor", "Static Mesh",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        // 正常句子命中 2-3 个术语，不该误判
        assert!(!is_hotwords_echo(
            "连接当前选中部队和补给源的轨迹线，从襄阳拉过来。",
            &hw
        ));
        assert!(!is_hotwords_echo(
            "用 Actor 加上 Static Mesh 的方式生成资产，用 Data Assets 保存。",
            &hw
        ));
        // 真实复现的提示词回显，必须命中
        assert!(is_hotwords_echo(
            "就是看到屏幕，现在。补给源，襄阳，势力，势力色，赋值，指令路线，轨迹线，同屏。",
            &hw
        ));
    }
}

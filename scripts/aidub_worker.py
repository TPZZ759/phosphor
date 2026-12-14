#!/usr/bin/env python3
"""Resource-bounded local AI Dub worker for Phosphor TV.

Pipeline:
  1. Check output cache (instant hit when non-empty .m4a already exists).
  2. Resolve media input (local file, local spool URL, or disk-spool block directory).
  3. Obtain timed English dialogue cues in priority order:
       (a) External VTT/SRT subtitle file (--subtitle)
       (b) Embedded English text subtitle track via ffprobe + ffmpeg
       (c) Local faster-whisper translate-to-English (VRAM-guarded CUDA or CPU int8)
  4. Synthesize timed English speech per cue with subtle multi-speaker variation
     (kokoro -> piper -> edge_tts -> Windows SAPI -> pyttsx3).
  5. Assemble streaming 48 kHz dialogue track in bounded RAM (<10 MB).
  6. Mix dubbed dialogue over original BGM/SFX using fast ffmpeg center-attenuation
     + sidechain ducking into an atomic cached .m4a file.
  7. Emit newline-delimited JSON progress events on stdout.
"""

from __future__ import annotations

import argparse
import ctypes
import gc
import html
import http.server
import json
import math
import os
import re
import shutil
import signal
import socketserver
import subprocess
import sys
import sysconfig
import tempfile
import threading
import time
import wave
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, List, Optional, Tuple

# ---------------------------------------------------------------------------
# Resource & Priority Guards (applied immediately)
# ---------------------------------------------------------------------------

MIN_FREE_VRAM_BYTES = 2 * 1024 * 1024 * 1024  # 2 GiB safety floor
HIGH_VRAM_BYTES = 4 * 1024 * 1024 * 1024      # 4 GiB for medium float16
SAMPLE_RATE = 48000
SPOOL_BLOCK_SIZE = 1 << 20  # 1 MiB blocks matching disk_spool.rs

_ACTIVE_PROCS: List[subprocess.Popen] = []
_ACTIVE_PROCS_LOCK = threading.Lock()
_CANCELLED = threading.Event()


def _configure_process_limits(max_threads: int) -> None:
    t = str(max(1, min(max_threads, 8)))
    for var in (
        "OMP_NUM_THREADS",
        "MKL_NUM_THREADS",
        "OPENBLAS_NUM_THREADS",
        "NUMEXPR_NUM_THREADS",
        "VECLIB_MAXIMUM_THREADS",
        "CT2_NUM_THREADS",
    ):
        os.environ[var] = t

    if sys.platform == "win32":
        try:
            BELOW_NORMAL_PRIORITY_CLASS = 0x00004000
            handle = ctypes.windll.kernel32.GetCurrentProcess()
            ctypes.windll.kernel32.SetPriorityClass(handle, BELOW_NORMAL_PRIORITY_CLASS)
        except Exception:
            pass


def _bootstrap_cuda_dlls() -> None:
    """Register PyTorch / NVIDIA wheel DLL directories on Windows so CUDA loads cleanly."""
    if not hasattr(os, "add_dll_directory"):
        return
    dirs: List[str] = []
    for sp in {sysconfig.get_path("purelib"), sysconfig.get_path("platlib")}:
        if not sp:
            continue
        torch_lib = os.path.join(sp, "torch", "lib")
        if os.path.isdir(torch_lib):
            dirs.append(torch_lib)
        nv_root = os.path.join(sp, "nvidia")
        if os.path.isdir(nv_root):
            try:
                for pkg in os.listdir(nv_root):
                    b = os.path.join(nv_root, pkg, "bin")
                    if os.path.isdir(b):
                        dirs.append(b)
            except OSError:
                pass
    for d in dirs:
        try:
            os.add_dll_directory(d)
            os.environ["PATH"] = d + os.pathsep + os.environ.get("PATH", "")
        except Exception:
            pass


def _win_creation_flags() -> int:
    if sys.platform == "win32":
        return 0x08004000  # CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    return 0


def _redact_url_creds(text: str) -> str:
    if not text:
        return ""
    out = re.sub(r"(?i)(username|password|token)=[^&\s\)\]]+", r"\1=***", text)
    out = re.sub(r"(?i)(/(?:movie|series|live|timeshift)/)[^/\s]+/[^/\s]+/", r"\1***/***/", out)
    out = re.sub(r"(https?://)[^/@\s]+:[^/@\s]+@", r"\1***:***@", out)
    return out


def emit(stage: str, pct: int, detail: str, eta_sec: Optional[float] = None, **extra) -> None:
    payload = {
        "stage": stage,
        "pct": max(0, min(100, int(pct))),
        "detail": _redact_url_creds(str(detail)),
        "etaSec": None if eta_sec is None else max(0, int(round(eta_sec))),
    }
    payload.update(extra)
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def _kill_active_procs() -> None:
    with _ACTIVE_PROCS_LOCK:
        procs = list(_ACTIVE_PROCS)
    for p in procs:
        try:
            p.terminate()
        except Exception:
            pass
    for p in procs:
        try:
            p.wait(timeout=2)
        except Exception:
            try:
                p.kill()
            except Exception:
                pass


def _handle_signal(_signum, _frame) -> None:
    _CANCELLED.set()
    _kill_active_procs()


def _run_cmd(args: List[str], timeout: float = 600.0) -> Tuple[int, bytes, bytes]:
    if _CANCELLED.is_set():
        raise InterruptedError("Job cancelled")
    proc = subprocess.Popen(
        args,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        creationflags=_win_creation_flags(),
    )
    with _ACTIVE_PROCS_LOCK:
        _ACTIVE_PROCS.append(proc)
    try:
        out, err = proc.communicate(timeout=timeout)
        return proc.returncode, out, err
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate()
        raise TimeoutError(f"Command timed out: {args[0]}")
    finally:
        with _ACTIVE_PROCS_LOCK:
            if proc in _ACTIVE_PROCS:
                _ACTIVE_PROCS.remove(proc)


# ---------------------------------------------------------------------------
# Disk-Spool Localhost Range Server (Zero Extra Network Connections)
# ---------------------------------------------------------------------------

class DiskSpoolServer:
    """Serves contiguous 1 MiB b_<idx>.blk disk-spool blocks over 127.0.0.1 with HTTP Range."""

    def __init__(self, spool_dir: Path) -> None:
        self.spool_dir = spool_dir
        meta_path = spool_dir / "meta.json"
        if not meta_path.is_file():
            raise FileNotFoundError("Disk spool meta.json not found")
        meta = json.loads(meta_path.read_text(encoding="utf-8-sig"))
        total = int(meta.get("total") or 0)
        if total <= 0:
            raise ValueError("Disk spool has unknown total size")
        n_blocks = (total + SPOOL_BLOCK_SIZE - 1) // SPOOL_BLOCK_SIZE
        for idx in range(n_blocks):
            bp = spool_dir / f"b_{idx}.blk"
            if not bp.is_file() or bp.stat().st_size == 0:
                raise FileNotFoundError(f"Disk spool incomplete (missing block {idx}/{n_blocks})")
        self.total = total
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.url: str = ""

    def start(self) -> str:
        spool_dir = self.spool_dir
        total = self.total

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def _parse_range(self) -> Tuple[int, int, bool]:
                hdr = self.headers.get("Range")
                if not hdr or not hdr.lower().startswith("bytes="):
                    return 0, total - 1, False
                spec = hdr[6:].split(",")[0].strip()
                s_part, _, e_part = spec.partition("-")
                if not s_part:
                    suf = max(1, int(e_part))
                    return max(0, total - suf), total - 1, True
                start = int(s_part)
                end = int(e_part) if e_part else total - 1
                end = min(end, total - 1)
                return start, end, True

            def do_HEAD(self):
                start, end, partial = self._parse_range()
                if start >= total or end < start:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{total}")
                    self.end_headers()
                    return
                length = end - start + 1
                self.send_response(206 if partial else 200)
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(length))
                if partial:
                    self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                self.end_headers()

            def do_GET(self):
                start, end, partial = self._parse_range()
                if start >= total or end < start:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{total}")
                    self.end_headers()
                    return
                length = end - start + 1
                self.send_response(206 if partial else 200)
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(length))
                if partial:
                    self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
                self.end_headers()
                pos = start
                remaining = length
                while remaining > 0:
                    blk_idx = pos // SPOOL_BLOCK_SIZE
                    blk_off = pos % SPOOL_BLOCK_SIZE
                    take = min(remaining, SPOOL_BLOCK_SIZE - blk_off)
                    bp = spool_dir / f"b_{blk_idx}.blk"
                    try:
                        with open(bp, "rb") as f:
                            f.seek(blk_off)
                            chunk = f.read(take)
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                        pos += len(chunk)
                        remaining -= len(chunk)
                    except (BrokenPipeError, ConnectionResetError):
                        break

        class ReusableTCPServer(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = ReusableTCPServer(("127.0.0.1", 0), Handler)
        port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        self.url = f"http://127.0.0.1:{port}/spool.media"
        return self.url

    def stop(self) -> None:
        if self._server is not None:
            try:
                self._server.shutdown()
                self._server.server_close()
            except Exception:
                pass
            self._server = None


# ---------------------------------------------------------------------------
# Subtitle / Cue Parsing & Multi-Speaker Assignment
# ---------------------------------------------------------------------------

@dataclass
class Cue:
    start: float
    end: float
    text: str
    speaker: int = 0


_TS_RE = re.compile(
    r"(?:(\d{1,2}):)?(\d{2}):(\d{2})[.,](\d{1,3})\s*-->\s*(?:(\d{1,2}):)?(\d{2}):(\d{2})[.,](\d{1,3})"
)
_TAG_RE = re.compile(r"<[^>]+>|\{\\[^}]*\}")
_SFX_ONLY_RE = re.compile(r"^\s*(?:[\[\(\{][^\]\)\}]+[\]\)\}]|[♪♫\-\s\.!\?]+)+\s*$")
_SPEAKER_LABEL_RE = re.compile(r"^([A-Z][A-Za-z0-9 _\-]{1,22}):\s+(.+)$")


def _parse_ts(h: Optional[str], m: str, s: str, ms: str) -> float:
    ms_val = int(ms.ljust(3, "0")[:3])
    return (int(h or 0) * 3600) + (int(m) * 60) + int(s) + (ms_val / 1000.0)


def _clean_cue_line(line: str) -> str:
    txt = _TAG_RE.sub("", line)
    txt = html.unescape(txt)
    txt = txt.replace("\u200b", "").replace("\ufeff", "")
    # Remove inline sound-effect brackets when dialogue surrounds them
    txt = re.sub(r"\[[^\]]{1,40}\]", " ", txt)
    txt = re.sub(r"\([^\)]{1,40}\)", " ", txt)
    txt = re.sub(r"[♪♫]+", " ", txt)
    txt = re.sub(r"\s+", " ", txt).strip()
    return txt


def parse_subtitle_text(raw: str) -> List[Cue]:
    """Parse WebVTT or SRT subtitle text into clean, timed, speaker-tagged dialogue cues."""
    text = raw.lstrip("\ufeff").replace("\r\n", "\n").replace("\r", "\n")
    blocks = re.split(r"\n\s*\n", text)
    raw_cues: List[Tuple[float, float, List[str]]] = []

    for blk in blocks:
        lines = [ln.strip() for ln in blk.split("\n") if ln.strip()]
        if not lines:
            continue
        if lines[0].upper().startswith(("WEBVTT", "NOTE", "STYLE", "REGION")):
            continue
        ts_idx = -1
        m = None
        for idx, ln in enumerate(lines[:3]):
            m = _TS_RE.search(ln)
            if m:
                ts_idx = idx
                break
        if ts_idx < 0 or m is None:
            continue
        start = _parse_ts(m.group(1), m.group(2), m.group(3), m.group(4))
        end = _parse_ts(m.group(5), m.group(6), m.group(7), m.group(8))
        if end <= start:
            end = start + 1.0
        body = lines[ts_idx + 1 :]
        if not body:
            continue
        raw_cues.append((start, end, body))

    raw_cues.sort(key=lambda item: item[0])

    cues: List[Cue] = []
    speaker_map: Dict[str, int] = {}
    next_speaker = 0
    last_speaker = 0
    last_end = -10.0

    for start, end, body in raw_cues:
        # Detect two-speaker dialogue dashes ("- Hello\n- Hi there")
        dash_lines = [ln for ln in body if re.match(r"^[-–—]\s*\S", ln)]
        if len(dash_lines) >= 2 and len(dash_lines) == len(body):
            dur = max(0.4, end - start)
            slice_dur = dur / len(dash_lines)
            for j, dl in enumerate(dash_lines):
                cleaned = _clean_cue_line(re.sub(r"^[-–—]\s*", "", dl))
                if not cleaned or _SFX_ONLY_RE.match(cleaned):
                    continue
                spk = (last_speaker + 1 + j) % 4
                cues.append(Cue(start + j * slice_dur, start + (j + 1) * slice_dur, cleaned, spk))
            if cues:
                last_speaker = cues[-1].speaker
                last_end = end
            continue

        joined_raw = " ".join(body)
        joined_raw = re.sub(r"^[-–—]\s*", "", joined_raw).strip()
        if _SFX_ONLY_RE.match(joined_raw):
            continue

        spk = last_speaker
        sm = _SPEAKER_LABEL_RE.match(joined_raw)
        if sm:
            name = sm.group(1).strip().lower()
            joined_raw = sm.group(2).strip()
            if name not in speaker_map:
                speaker_map[name] = next_speaker % 4
                next_speaker += 1
            spk = speaker_map[name]
        else:
            gap = start - last_end
            # Conversational turn-taking heuristic: alternate subtly on clear speaker pauses
            if cues and 0.35 <= gap <= 4.5:
                spk = (last_speaker + 1) % 2
            elif gap > 6.0:
                spk = 0

        cleaned = _clean_cue_line(joined_raw)
        if not cleaned or len(cleaned) < 2 or _SFX_ONLY_RE.match(cleaned):
            continue
        # Deduplicate identical consecutive lines
        if cues and cues[-1].text.lower() == cleaned.lower() and start - cues[-1].end < 0.5:
            cues[-1].end = max(cues[-1].end, end)
            last_end = cues[-1].end
            continue

        cues.append(Cue(start, end, cleaned, spk))
        last_speaker = spk
        last_end = end

    return cues


# ---------------------------------------------------------------------------
# Capability Probing (CUDA VRAM, Whisper, FFmpeg, TTS)
# ---------------------------------------------------------------------------

def _get_cuda_info() -> Tuple[bool, int, int]:
    """Return (cuda_available, free_vram_mb, total_vram_mb)."""
    try:
        import torch
        if torch.cuda.is_available():
            free_b, total_b = torch.cuda.mem_get_info()
            return True, int(free_b // (1024 * 1024)), int(total_b // (1024 * 1024))
    except Exception:
        pass
    return False, 0, 0


def _probe_sapi_voices() -> List[str]:
    if sys.platform != "win32":
        return []
    try:
        import pythoncom
        import win32com.client
        pythoncom.CoInitialize()
        sp = None
        coll = None
        try:
            sp = win32com.client.Dispatch("SAPI.SpVoice")
            coll = sp.GetVoices()
            return [coll.Item(i).GetDescription() for i in range(coll.Count)]
        finally:
            coll = None
            sp = None
            gc.collect()
            pythoncom.CoUninitialize()
    except Exception:
        return []


def _detect_tts_engines() -> Tuple[str, List[str], List[str]]:
    """Return (best_engine, available_engines, voice_names)."""
    avail: List[str] = []
    voices: List[str] = []

    for mod_name, eng in (("kokoro", "kokoro"), ("kokoro_onnx", "kokoro"), ("piper", "piper")):
        try:
            __import__(mod_name)
            if eng not in avail:
                avail.append(eng)
        except Exception:
            pass
    if "piper" not in avail and shutil.which("piper"):
        avail.append("piper")

    try:
        __import__("edge_tts")
        avail.append("edge")
    except Exception:
        pass

    sapi_voices = _probe_sapi_voices()
    if sapi_voices:
        avail.append("sapi")
        voices.extend(sapi_voices)

    try:
        __import__("pyttsx3")
        avail.append("pyttsx3")
    except Exception:
        pass

    best = avail[0] if avail else "none"
    return best, avail, voices


def probe_capabilities() -> dict:
    _bootstrap_cuda_dlls()
    ffmpeg_ok = bool(shutil.which("ffmpeg"))
    ffprobe_ok = bool(shutil.which("ffprobe"))
    whisper_ok = False
    try:
        __import__("faster_whisper")
        whisper_ok = True
    except Exception:
        pass
    cuda_ok, free_mb, total_mb = _get_cuda_info()
    best_tts, tts_engines, voices = _detect_tts_engines()
    return {
        "ok": ffmpeg_ok and best_tts != "none",
        "ffmpegAvailable": ffmpeg_ok,
        "ffprobeAvailable": ffprobe_ok,
        "whisperAvailable": whisper_ok,
        "cudaAvailable": cuda_ok,
        "cudaSafe": cuda_ok and (free_mb * 1024 * 1024 >= MIN_FREE_VRAM_BYTES),
        "freeVramMb": free_mb,
        "totalVramMb": total_mb,
        "ttsAvailable": best_tts != "none",
        "ttsEngine": best_tts,
        "ttsEngines": tts_engines,
        "voices": voices,
    }


# ---------------------------------------------------------------------------
# Media Probing, Audio Extraction & Subtitle Extraction
# ---------------------------------------------------------------------------

def _ffmpeg_input_args(media_src: str, user_agent: str, max_threads: int) -> List[str]:
    args = [
        "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-threads", str(max_threads),
    ]
    if media_src.startswith(("http://", "https://")):
        if user_agent and not media_src.startswith("http://127.0.0.1"):
            args += ["-user_agent", user_agent]
        args += [
            "-rw_timeout", "20000000",
            "-protocol_whitelist", "http,https,tcp,tls,crypto",
        ]
    args += ["-i", media_src]
    return args


def probe_media(media_src: str, user_agent: str) -> Tuple[float, Optional[int]]:
    """Return (duration_sec, best_english_text_sub_stream_index)."""
    args = [
        "ffprobe", "-v", "quiet", "-print_format", "json",
        "-show_format", "-show_streams",
    ]
    if media_src.startswith(("http://", "https://")):
        if user_agent and not media_src.startswith("http://127.0.0.1"):
            args += ["-user_agent", user_agent]
        args += ["-rw_timeout", "15000000"]
    args.append(media_src)

    rc, out, _ = _run_cmd(args, timeout=45.0)
    if rc != 0 or not out:
        return 0.0, None

    try:
        info = json.loads(out.decode("utf-8", errors="replace"))
    except Exception:
        return 0.0, None

    dur = 0.0
    try:
        dur = float((info.get("format") or {}).get("duration") or 0.0)
    except Exception:
        dur = 0.0

    text_codecs = {"subrip", "srt", "ass", "ssa", "webvtt", "mov_text", "text"}
    best_sub_idx: Optional[int] = None
    best_score = -1

    for st in info.get("streams") or []:
        if st.get("codec_type") == "audio" and dur <= 0:
            try:
                dur = float(st.get("duration") or 0.0)
            except Exception:
                pass
        if st.get("codec_type") != "subtitle":
            continue
        codec = str(st.get("codec_name") or "").lower()
        if codec not in text_codecs:
            continue
        tags = {str(k).lower(): str(v).lower() for k, v in (st.get("tags") or {}).items()}
        lang = tags.get("language", "")
        title = tags.get("title", "")
        is_en = lang in ("en", "eng", "english") or lang.startswith("en-") or "english" in title
        if not is_en:
            continue
        score = 100
        disp = st.get("disposition") or {}
        if disp.get("default"):
            score += 15
        if disp.get("forced") or "forced" in title or "sign" in title or "song" in title:
            score -= 60
        if "sdh" in title or "hi" in title.split():
            score -= 10
        if score > best_score:
            best_score = score
            best_sub_idx = int(st["index"])

    return dur, best_sub_idx


def extract_embedded_sub(
    media_src: str, sub_stream_idx: int, dest_vtt: Path, user_agent: str, max_threads: int
) -> bool:
    args = _ffmpeg_input_args(media_src, user_agent, max_threads) + [
        "-map", f"0:{sub_stream_idx}",
        "-f", "webvtt",
        str(dest_vtt),
    ]
    rc, _, _ = _run_cmd(args, timeout=180.0)
    return rc == 0 and dest_vtt.is_file() and dest_vtt.stat().st_size > 24


def extract_reference_audio(
    media_src: str,
    dest_wav: Path,
    user_agent: str,
    max_threads: int,
    asr_wav: Optional[Path] = None,
) -> float:
    """Extract stereo 48 kHz WAV (and optionally 16 kHz mono WAV for ASR) in a single ffmpeg pass."""
    args = _ffmpeg_input_args(media_src, user_agent, max_threads) + [
        "-vn", "-map", "0:a:0",
        "-ac", "2", "-ar", str(SAMPLE_RATE), "-c:a", "pcm_s16le",
        str(dest_wav),
    ]
    if asr_wav is not None:
        args += [
            "-vn", "-map", "0:a:0",
            "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le",
            str(asr_wav),
        ]
    rc, _, err = _run_cmd(args, timeout=600.0)
    if rc != 0 or not dest_wav.is_file() or dest_wav.stat().st_size <= 44:
        msg = _redact_url_creds(err.decode("utf-8", errors="replace").strip())
        raise RuntimeError(f"Audio extraction failed: {msg[:200] or 'ffmpeg error'}")

    with wave.open(str(dest_wav), "rb") as wf:
        frames = wf.getnframes()
        rate = wf.getframerate() or SAMPLE_RATE
        return frames / float(rate)


# ---------------------------------------------------------------------------
# Local Faster-Whisper Translation (VRAM-Guarded)
# ---------------------------------------------------------------------------

def transcribe_translate_whisper(
    asr_wav: Path,
    source_lang: str,
    max_threads: int,
    duration_sec: float,
) -> Tuple[List[Cue], str]:
    """Translate speech to English cues using faster-whisper with strict VRAM safety."""
    from faster_whisper import WhisperModel

    cuda_ok, free_mb, _ = _get_cuda_info()
    free_bytes = free_mb * 1024 * 1024

    attempts: List[Tuple[str, str, str]] = []
    if cuda_ok and free_bytes >= HIGH_VRAM_BYTES:
        attempts = [
            ("medium", "cuda", "int8_float16"),
            ("small", "cuda", "int8_float16"),
            ("small", "cpu", "int8"),
        ]
    elif cuda_ok and free_bytes >= MIN_FREE_VRAM_BYTES:
        attempts = [
            ("small", "cuda", "int8_float16"),
            ("small", "cpu", "int8"),
        ]
    else:
        attempts = [("small", "cpu", "int8"), ("base", "cpu", "int8")]

    model = None
    chosen = ""
    last_err: Optional[Exception] = None
    for name, dev, ct in attempts:
        if _CANCELLED.is_set():
            raise InterruptedError("Job cancelled")
        # Re-verify VRAM immediately before each CUDA allocation
        if dev == "cuda":
            ok_now, free_now_mb, _ = _get_cuda_info()
            if not ok_now or free_now_mb * 1024 * 1024 < MIN_FREE_VRAM_BYTES:
                continue
        try:
            emit("transcribe", 22, f"Loading Whisper {name} ({dev}/{ct})", None)
            model = WhisperModel(name, device=dev, compute_type=ct, cpu_threads=max_threads)
            chosen = f"{name} ({dev}/{ct})"
            break
        except Exception as exc:
            last_err = exc

    if model is None:
        raise RuntimeError(f"Unable to load faster-whisper model: {last_err}")

    cues: List[Cue] = []
    try:
        lang_arg = source_lang.strip().lower()
        if not lang_arg or lang_arg == "auto":
            lang_arg = None
        segs, info = model.transcribe(
            str(asr_wav),
            language=lang_arg,
            task="translate",
            vad_filter=True,
            vad_parameters={"min_silence_duration_ms": 450},
            beam_size=3,
        )
        total_dur = float(getattr(info, "duration", 0.0) or duration_sec or 0.0)
        t0 = time.monotonic()
        last_emit = t0
        last_spk = 0
        last_end = -10.0

        for seg in segs:
            if _CANCELLED.is_set():
                raise InterruptedError("Job cancelled")
            txt = _clean_cue_line(seg.text or "")
            if not txt or _SFX_ONLY_RE.match(txt):
                continue
            start = max(0.0, float(seg.start))
            end = max(start + 0.35, float(seg.end))
            gap = start - last_end
            spk = (last_speaker := (last_spk + 1) % 2 if (cues and 0.4 <= gap <= 4.5) else (0 if gap > 6.0 else last_spk))
            cues.append(Cue(start, end, txt, spk))
            last_spk = last_speaker
            last_end = end

            now = time.monotonic()
            if now - last_emit >= 1.0 or len(cues) % 10 == 0:
                frac = min(1.0, end / total_dur) if total_dur > 1.0 else min(0.95, len(cues) / 200.0)
                pct = 24 + int(frac * 26)
                eta = ((now - t0) / frac * (1.0 - frac)) if frac > 0.05 else None
                emit("transcribe", pct, f"Translating speech ({len(cues)} cues · {chosen})", eta)
                last_emit = now
    finally:
        # Release VRAM immediately before TTS & mixing
        del model
        gc.collect()
        try:
            import torch
            if torch.cuda.is_available():
                torch.cuda.empty_cache()
        except Exception:
            pass

    return cues, chosen


# ---------------------------------------------------------------------------
# Speech Synthesis Backends (kokoro -> piper -> edge_tts -> Windows SAPI -> pyttsx3)
# ---------------------------------------------------------------------------

def _read_wav_mono_f32(path: Path) -> Tuple["np.ndarray", int]:
    import numpy as np

    with wave.open(str(path), "rb") as wf:
        ch = wf.getnchannels()
        sw = wf.getsampwidth()
        sr = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    if not raw:
        return np.zeros(0, dtype=np.float32), sr or SAMPLE_RATE
    if sw == 2:
        data = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    elif sw == 1:
        data = (np.frombuffer(raw, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    elif sw == 4:
        data = np.frombuffer(raw, dtype=np.int32).astype(np.float32) / 2147483648.0
    else:
        raise ValueError(f"Unsupported WAV sample width: {sw}")
    if ch > 1:
        data = data.reshape(-1, ch).mean(axis=1)
    return data, sr


def _trim_silence(samples: "np.ndarray", sr: int, thresh: float = 0.012, pad_ms: int = 25) -> "np.ndarray":
    import numpy as np

    if samples.size == 0:
        return samples
    mag = np.abs(samples)
    idx = np.flatnonzero(mag > thresh)
    if idx.size == 0:
        return samples[: min(samples.size, int(sr * 0.1))]
    pad = int(sr * pad_ms / 1000.0)
    lo = max(0, int(idx[0]) - pad)
    hi = min(samples.size, int(idx[-1]) + pad)
    return samples[lo:hi]


def _resample_f32(samples: "np.ndarray", src_sr: int, dst_sr: int) -> "np.ndarray":
    import numpy as np

    if samples.size == 0 or src_sr == dst_sr:
        return samples
    try:
        from scipy.signal import resample_poly
        g = math.gcd(src_sr, dst_sr)
        return resample_poly(samples, dst_sr // g, src_sr // g).astype(np.float32)
    except Exception:
        new_len = max(1, int(round(samples.size * dst_sr / float(src_sr))))
        x_old = np.linspace(0.0, 1.0, samples.size, endpoint=False)
        x_new = np.linspace(0.0, 1.0, new_len, endpoint=False)
        return np.interp(x_new, x_old, samples).astype(np.float32)


def _time_stretch_ffmpeg(samples: "np.ndarray", sr: int, tempo: float, tmp_dir: Path, max_threads: int) -> "np.ndarray":
    """Pitch-preserving speed adjustment via ffmpeg atempo (used only when a cue overflows its slot)."""
    import numpy as np

    tempo = max(0.8, min(1.45, tempo))
    if abs(tempo - 1.0) < 0.04 or samples.size < sr // 10:
        return samples
    in_wav = tmp_dir / "_tempo_in.wav"
    out_wav = tmp_dir / "_tempo_out.wav"
    pcm = np.clip(samples * 32767.0, -32768, 32767).astype(np.int16)
    with wave.open(str(in_wav), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(pcm.tobytes())
    rc, _, _ = _run_cmd(
        [
            "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
            "-threads", str(max_threads),
            "-i", str(in_wav),
            "-filter:a", f"atempo={tempo:.3f}",
            "-ac", "1", "-ar", str(sr), "-c:a", "pcm_s16le",
            str(out_wav),
        ],
        timeout=30.0,
    )
    if rc == 0 and out_wav.is_file():
        stretched, _ = _read_wav_mono_f32(out_wav)
        return stretched
    return samples


class BaseTtsEngine:
    name = "base"

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        raise NotImplementedError

    def close(self) -> None:
        pass


class SapiTtsEngine(BaseTtsEngine):
    """Fast, offline, zero-VRAM Windows SAPI synthesizer with multi-voice speaker assignment."""

    name = "sapi"

    def __init__(self, lang: str = "en") -> None:
        import pythoncom
        import win32com.client

        self._pythoncom = pythoncom
        self._win32 = win32com.client
        pythoncom.CoInitialize()
        self._com_init = True
        self._sp = win32com.client.Dispatch("SAPI.SpVoice")
        coll = self._sp.GetVoices()
        all_voices = [coll.Item(i) for i in range(coll.Count)]
        en_voices = [v for v in all_voices if "english" in v.GetDescription().lower() or "en-" in v.Id.lower()]
        self._voices = en_voices or all_voices
        if not self._voices:
            raise RuntimeError("No Windows SAPI voices available")
        # Order voices cleanly so speaker 0 and speaker 1 alternate distinct voices when >=2 exist
        self._seq = 0

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        self._seq += 1
        out_wav = tmp_dir / f"_sapi_{self._seq}.wav"
        voice = self._voices[speaker % len(self._voices)]
        self._sp.Voice = voice
        # Map rate_hint (0.85..1.45) to SAPI Rate (-2..+4) with subtle speaker cadence variation
        base_rate = 1 if (speaker % 2 == 0) else 2
        if rate_hint > 1.10:
            delta = min(4, int(round((rate_hint - 1.0) * 8.0)))
        elif rate_hint < 0.92:
            delta = -1
        else:
            delta = 0
        self._sp.Rate = max(-2, min(5, base_rate + delta))
        self._sp.Volume = 100

        # Subtle XML pitch variation when >2 speaker slots reuse a voice
        pitch_semi = 0
        if len(self._voices) == 1 and (speaker % 2 == 1):
            pitch_semi = 2
        elif speaker >= len(self._voices):
            pitch_semi = 1 if (speaker % 2 == 1) else -1

        fs = self._win32.Dispatch("SAPI.SpFileStream")
        fs.Open(str(out_wav), 3, False)  # SSFMCreateForWrite = 3
        try:
            self._sp.AudioOutputStream = fs
            if pitch_semi != 0:
                escaped = html.escape(text)
                xml_txt = f'<pitch absmiddle="{pitch_semi}">{escaped}</pitch>'
                self._sp.Speak(xml_txt, 8)  # SVSFIsXML = 8
            else:
                self._sp.Speak(text, 0)
        finally:
            fs.Close()
        try:
            return _read_wav_mono_f32(out_wav)
        finally:
            try:
                out_wav.unlink(missing_ok=True)
            except OSError:
                pass

    def close(self) -> None:
        if getattr(self, "_com_init", False):
            self._voices = []
            self._sp = None
            gc.collect()
            try:
                self._pythoncom.CoUninitialize()
            except Exception:
                pass
            self._com_init = False


class Pyttsx3TtsEngine(BaseTtsEngine):
    name = "pyttsx3"

    def __init__(self) -> None:
        import pyttsx3
        self._eng = pyttsx3.init()
        self._voices = self._eng.getProperty("voices") or []
        self._seq = 0

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        self._seq += 1
        out_wav = tmp_dir / f"_pyttsx3_{self._seq}.wav"
        if self._voices:
            self._eng.setProperty("voice", self._voices[speaker % len(self._voices)].id)
        self._eng.setProperty("rate", int(180 * max(0.85, min(1.35, rate_hint))))
        self._eng.save_to_file(text, str(out_wav))
        self._eng.runAndWait()
        try:
            return _read_wav_mono_f32(out_wav)
        finally:
            try:
                out_wav.unlink(missing_ok=True)
            except OSError:
                pass


class EdgeTtsEngine(BaseTtsEngine):
    name = "edge"

    VOICES = [
        "en-US-AndrewNeural",
        "en-US-AvaNeural",
        "en-US-BrianNeural",
        "en-US-EmmaNeural",
    ]

    def __init__(self, max_threads: int) -> None:
        import asyncio
        import edge_tts
        self._asyncio = asyncio
        self._edge_tts = edge_tts
        self._max_threads = max_threads
        self._seq = 0

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        self._seq += 1
        mp3_path = tmp_dir / f"_edge_{self._seq}.mp3"
        wav_path = tmp_dir / f"_edge_{self._seq}.wav"
        voice = self.VOICES[speaker % len(self.VOICES)]
        pct = int(round((max(0.85, min(1.35, rate_hint)) - 1.0) * 100))
        rate_str = f"{pct:+d}%"

        async def _gen():
            comm = self._edge_tts.Communicate(text, voice=voice, rate=rate_str)
            await comm.save(str(mp3_path))

        self._asyncio.run(_gen())
        rc, _, _ = _run_cmd(
            [
                "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
                "-threads", str(self._max_threads),
                "-i", str(mp3_path),
                "-ac", "1", "-ar", str(SAMPLE_RATE), "-c:a", "pcm_s16le",
                str(wav_path),
            ],
            timeout=30.0,
        )
        mp3_path.unlink(missing_ok=True)
        if rc != 0 or not wav_path.is_file():
            raise RuntimeError("edge-tts decode failed")
        try:
            return _read_wav_mono_f32(wav_path)
        finally:
            wav_path.unlink(missing_ok=True)


class KokoroTtsEngine(BaseTtsEngine):
    name = "kokoro"

    VOICES = ["am_michael", "af_heart", "am_fenrir", "af_bella"]

    def __init__(self) -> None:
        from kokoro import KPipeline  # type: ignore

        cuda_ok, free_mb, _ = _get_cuda_info()
        dev = "cuda" if (cuda_ok and free_mb * 1024 * 1024 >= MIN_FREE_VRAM_BYTES) else "cpu"
        self._pipe = KPipeline(lang_code="a", device=dev)

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        import numpy as np

        voice = self.VOICES[speaker % len(self.VOICES)]
        speed = max(0.85, min(1.35, rate_hint))
        chunks = []
        for _, _, audio in self._pipe(text, voice=voice, speed=speed):
            if audio is not None and len(audio) > 0:
                chunks.append(np.asarray(audio, dtype=np.float32))
        if not chunks:
            return np.zeros(0, dtype=np.float32), 24000
        return np.concatenate(chunks), 24000

    def close(self) -> None:
        self._pipe = None
        gc.collect()
        try:
            import torch
            if torch.cuda.is_available():
                torch.cuda.empty_cache()
        except Exception:
            pass


class PiperTtsEngine(BaseTtsEngine):
    """Local neural TTS via piper CLI when an .onnx voice model is available."""

    name = "piper"

    def __init__(self) -> None:
        exe = shutil.which("piper")
        if not exe:
            raise RuntimeError("piper binary not found")
        model = os.environ.get("PHOSPHOR_PIPER_MODEL", "").strip()
        if not model or not os.path.isfile(model):
            raise RuntimeError("PHOSPHOR_PIPER_MODEL not configured")
        self._exe = exe
        self._model = model
        self._seq = 0

    def synthesize(self, text: str, speaker: int, rate_hint: float, tmp_dir: Path) -> Tuple["np.ndarray", int]:
        self._seq += 1
        out_wav = tmp_dir / f"_piper_{self._seq}.wav"
        length_scale = max(0.72, min(1.25, 1.0 / max(0.8, min(1.38, rate_hint))))
        proc = subprocess.Popen(
            [
                self._exe,
                "--model", self._model,
                "--length_scale", f"{length_scale:.3f}",
                "--output_file", str(out_wav),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            creationflags=_win_creation_flags(),
        )
        try:
            _, err = proc.communicate(input=(text + "\n").encode("utf-8"), timeout=30.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise RuntimeError("piper timed out")
        if proc.returncode != 0 or not out_wav.is_file():
            raise RuntimeError(f"piper failed: {err.decode('utf-8', errors='replace')[:120]}")
        try:
            return _read_wav_mono_f32(out_wav)
        finally:
            out_wav.unlink(missing_ok=True)


def create_tts_engine(preferred: str, lang: str, max_threads: int) -> BaseTtsEngine:
    order = (
        ["kokoro", "piper", "edge", "sapi", "pyttsx3"]
        if preferred == "auto"
        else [preferred, "sapi", "pyttsx3"]
    )
    errors: List[str] = []
    for name in order:
        try:
            if name == "kokoro":
                return KokoroTtsEngine()
            if name == "piper":
                return PiperTtsEngine()
            if name == "edge":
                return EdgeTtsEngine(max_threads)
            if name == "sapi":
                return SapiTtsEngine(lang)
            if name == "pyttsx3":
                return Pyttsx3TtsEngine()
        except Exception as exc:
            errors.append(f"{name}: {exc}")
    raise RuntimeError("No working TTS engine available (" + "; ".join(errors[:3]) + ")")


# ---------------------------------------------------------------------------
# Streaming Low-RAM Dialogue Track Builder + BGM-Preserving FFmpeg Mix
# ---------------------------------------------------------------------------

def _normalize_speech(samples: "np.ndarray", target_rms: float = 0.16) -> "np.ndarray":
    import numpy as np

    if samples.size == 0:
        return samples
    rms = float(np.sqrt(np.mean(samples * samples)))
    if rms > 1e-5:
        gain = min(4.0, target_rms / rms)
        samples = samples * gain
    # Soft-clip peaks cleanly above 0.92
    peak = float(np.max(np.abs(samples)))
    if peak > 0.92:
        samples = samples * (0.92 / peak)
    # 8ms fade in/out to prevent clicks
    fade = min(int(SAMPLE_RATE * 0.008), samples.size // 4)
    if fade > 1:
        ramp = np.linspace(0.0, 1.0, fade, dtype=np.float32)
        samples[:fade] *= ramp
        samples[-fade:] *= ramp[::-1]
    return samples


def build_dialogue_track(
    cues: List[Cue],
    duration_sec: float,
    engine: BaseTtsEngine,
    tmp_dir: Path,
    max_threads: int,
) -> Path:
    """Synthesize cues and write a 48 kHz mono WAV sequentially using a tiny rolling buffer (<8 MB RAM)."""
    import numpy as np

    dub_wav = tmp_dir / "dub_dialogue.wav"
    total_samples = max(int(math.ceil(duration_sec * SAMPLE_RATE)), SAMPLE_RATE)

    # Rolling mix window avoids allocating full-movie RAM while allowing gentle overlap handling
    buf = np.zeros(0, dtype=np.float32)
    buf_start_sample = 0

    t0 = time.monotonic()
    last_emit = t0
    fallback_engine: Optional[BaseTtsEngine] = None

    def flush_until(wf: wave.Wave_write, target_sample: int) -> None:
        nonlocal buf, buf_start_sample
        target_sample = min(target_sample, total_samples)
        if target_sample <= buf_start_sample:
            return
        advance = target_sample - buf_start_sample
        if advance <= buf.size:
            chunk = buf[:advance]
            buf = buf[advance:]
        else:
            chunk = buf
            pad_zeros = advance - buf.size
            buf = np.zeros(0, dtype=np.float32)
            if chunk.size > 0:
                pcm = np.clip(chunk * 32767.0, -32768, 32767).astype(np.int16)
                wf.writeframes(pcm.tobytes())
            # Write silence in bounded 1-second chunks
            zero_blk = np.zeros(SAMPLE_RATE, dtype=np.int16).tobytes()
            while pad_zeros > 0:
                n = min(pad_zeros, SAMPLE_RATE)
                wf.writeframes(zero_blk[: n * 2])
                pad_zeros -= n
            buf_start_sample = target_sample
            return
        pcm = np.clip(chunk * 32767.0, -32768, 32767).astype(np.int16)
        wf.writeframes(pcm.tobytes())
        buf_start_sample = target_sample

    with wave.open(str(dub_wav), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(SAMPLE_RATE)

        n_cues = len(cues)
        for i, cue in enumerate(cues):
            if _CANCELLED.is_set():
                raise InterruptedError("Job cancelled")

            cue_start_s = max(0.0, cue.start)
            if cue_start_s >= duration_sec - 0.15:
                continue

            next_start = cues[i + 1].start if (i + 1 < n_cues) else duration_sec
            cue_dur = max(0.5, cue.end - cue_start_s)
            avail_dur = max(0.6, min(next_start - cue_start_s - 0.06, max(cue_dur + 0.55, cue_dur * 1.25)))
            avail_dur = min(avail_dur, max(0.5, duration_sec - cue_start_s - 0.05))

            # Estimate speech rate hint from characters/sec (~15 chars/sec normal English)
            est_sec = max(0.4, len(cue.text) / 15.0)
            rate_hint = max(0.95, min(1.30, est_sec / avail_dur)) if est_sec > avail_dur else 1.0

            try:
                raw_audio, sr = engine.synthesize(cue.text, cue.speaker, rate_hint, tmp_dir)
            except Exception:
                # Graceful mid-job fallback (e.g. if online edge-tts drops connection)
                if fallback_engine is None and engine.name != "sapi":
                    fallback_engine = create_tts_engine("sapi", "en", max_threads)
                if fallback_engine is not None:
                    raw_audio, sr = fallback_engine.synthesize(cue.text, cue.speaker, rate_hint, tmp_dir)
                else:
                    continue

            trimmed = _trim_silence(raw_audio, sr)
            if trimmed.size == 0:
                continue
            resampled = _resample_f32(trimmed, sr, SAMPLE_RATE)

            # Time-compress smoothly if synthesized clip still exceeds the slot window
            clip_dur = resampled.size / float(SAMPLE_RATE)
            if clip_dur > avail_dur and avail_dur >= 0.45:
                need_tempo = min(1.42, clip_dur / avail_dur)
                if need_tempo > 1.06:
                    resampled = _time_stretch_ffmpeg(resampled, SAMPLE_RATE, need_tempo, tmp_dir, max_threads)

            resampled = _normalize_speech(resampled)

            start_idx = int(round(cue_start_s * SAMPLE_RATE))
            if start_idx < buf_start_sample:
                start_idx = buf_start_sample
            flush_until(wf, start_idx)

            end_idx = min(total_samples, start_idx + resampled.size)
            usable = end_idx - start_idx
            if usable <= 0:
                continue

            rel_start = start_idx - buf_start_sample
            need_len = rel_start + usable
            if need_len > buf.size:
                buf = np.pad(buf, (0, need_len - buf.size), mode="constant")
            buf[rel_start : rel_start + usable] = np.clip(
                buf[rel_start : rel_start + usable] + resampled[:usable], -1.0, 1.0
            )

            now = time.monotonic()
            if now - last_emit >= 0.8 or i == n_cues - 1:
                frac = (i + 1) / float(max(1, n_cues))
                pct = 50 + int(frac * 36)
                eta = ((now - t0) / frac * (1.0 - frac)) if frac > 0.05 else None
                emit("tts", pct, f"Synthesizing cue {i + 1}/{n_cues} ({engine.name})", eta)
                last_emit = now

        flush_until(wf, total_samples)

    if fallback_engine is not None:
        fallback_engine.close()
    return dub_wav


def mix_dub_with_bgm(
    orig_wav: Path,
    dub_wav: Path,
    out_m4a: Path,
    max_threads: int,
) -> None:
    """Preserve BGM/SFX using fast center-attenuation + sidechain ducking and encode atomic .m4a."""
    out_m4a.parent.mkdir(parents=True, exist_ok=True)
    tmp_out = out_m4a.parent / f".{out_m4a.name}.{os.getpid()}.tmp.m4a"

    # Filtergraph:
    # - [0:a] Original stereo audio -> gentle center vocal reduction (mlev=0.52 keeps mono & BGM alive,
    #   slev=1.10 preserves stereo music/SFX) + mild vocal-band dip (-3.5 dB @ 1.4 kHz).
    # - [1:a] Dubbed English speech -> clean high-pass (85 Hz), slight presence boost (+2 dB @ 3 kHz),
    #   split into sidechain detector [dub_sc] and stereo program [dub_st].
    # - sidechaincompress ducks original bed smoothly during speech and restores BGM/SFX between lines.
    # - amix + alimiter outputs clean, broadcast-ready stereo AAC.
    filter_complex = (
        "[0:a]aformat=sample_rates=48000:channel_layouts=stereo,"
        "stereotools=mlev=0.52:slev=1.10,"
        "equalizer=f=1400:t=q:w=1.1:g=-3.5[bed];"
        "[1:a]aformat=sample_rates=48000:channel_layouts=stereo,"
        "highpass=f=85,equalizer=f=3000:t=q:w=1.2:g=2.0,"
        "asplit=2[dub_sc][dub_mix];"
        "[bed][dub_sc]sidechaincompress=threshold=0.018:ratio=7:attack=20:release=300:makeup=1[bed_ducked];"
        "[bed_ducked][dub_mix]amix=inputs=2:duration=first:dropout_transition=2:normalize=0,"
        "alimiter=limit=0.95[out]"
    )

    args = [
        "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-threads", str(max_threads),
        "-i", str(orig_wav),
        "-i", str(dub_wav),
        "-filter_complex", filter_complex,
        "-map", "[out]",
        "-c:a", "aac", "-b:a", "192k",
        "-movflags", "+faststart",
        str(tmp_out),
    ]
    try:
        rc, _, err = _run_cmd(args, timeout=600.0)
        if rc != 0 or not tmp_out.is_file() or tmp_out.stat().st_size < 1024:
            msg = _redact_url_creds(err.decode("utf-8", errors="replace").strip())
            raise RuntimeError(f"FFmpeg dub mix failed: {msg[:200] or 'encode error'}")
        os.replace(tmp_out, out_m4a)
    finally:
        if tmp_out.exists():
            try:
                tmp_out.unlink()
            except OSError:
                pass


# ---------------------------------------------------------------------------
# Main Orchestration
# ---------------------------------------------------------------------------

def run_pipeline(args: argparse.Namespace) -> int:
    _configure_process_limits(args.max_threads)
    _bootstrap_cuda_dlls()

    out_path = Path(args.output)
    if not args.force and out_path.is_file() and out_path.stat().st_size >= 1024:
        emit("done", 100, "Loaded cached AI Dub", 0, output=str(out_path), cached=True)
        return 0

    if not shutil.which("ffmpeg"):
        emit("error", 0, "ffmpeg not found in PATH")
        return 1

    emit("init", 2, "Initializing local AI Dub worker", None)

    spool_srv: Optional[DiskSpoolServer] = None
    tmp_root = Path(args.temp_dir) if args.temp_dir else Path(tempfile.mkdtemp(prefix="phosphor_aidub_"))
    owns_tmp = not bool(args.temp_dir)
    tmp_root.mkdir(parents=True, exist_ok=True)
    tts_engine: Optional[BaseTtsEngine] = None

    try:
        media_src = (args.input or "").strip()
        if not media_src and args.spool_dir:
            emit("init", 4, "Mounting local disk spool cache (0 network connections)", None)
            spool_srv = DiskSpoolServer(Path(args.spool_dir))
            media_src = spool_srv.start()

        if not media_src:
            raise ValueError("No media input or disk spool directory provided")

        # 1) Probe duration & embedded English subtitles
        emit("extract", 6, "Inspecting media streams", None)
        probed_dur, emb_sub_idx = probe_media(media_src, args.user_agent or "")
        if probed_dur <= 0 and args.duration_hint and args.duration_hint > 0:
            probed_dur = float(args.duration_hint)

        # 2) Check cue source (a) external subtitle, (b) embedded subtitle, else (c) whisper ASR
        cues: List[Cue] = []
        cue_source = ""
        if args.subtitle and Path(args.subtitle).is_file():
            raw_sub = Path(args.subtitle).read_text(encoding="utf-8", errors="replace")
            cues = parse_subtitle_text(raw_sub)
            if cues:
                cue_source = "subtitle"

        need_asr = False
        if not cues and emb_sub_idx is not None:
            emit("extract", 10, "Extracting embedded English subtitles", None)
            emb_vtt = tmp_root / "embedded.vtt"
            if extract_embedded_sub(media_src, emb_sub_idx, emb_vtt, args.user_agent or "", args.max_threads):
                cues = parse_subtitle_text(emb_vtt.read_text(encoding="utf-8", errors="replace"))
                if cues:
                    cue_source = "embedded_subtitle"

        if not cues:
            need_asr = True

        # 3) Extract original audio (and 16kHz ASR audio in the same pass if needed)
        emit("extract", 14, "Extracting reference audio track", None)
        orig_wav = tmp_root / "orig_stereo.wav"
        asr_wav = (tmp_root / "asr_mono16k.wav") if need_asr else None
        actual_dur = extract_reference_audio(
            media_src, orig_wav, args.user_agent or "", args.max_threads, asr_wav=asr_wav
        )
        duration_sec = actual_dur if actual_dur > 0 else max(probed_dur, 1.0)

        # Signal Rust caller that upstream reading is complete so any IPTV slot lease can be released immediately!
        emit("extract_done", 20, f"Extracted {duration_sec:.1f}s reference audio", None, durationSec=round(duration_sec, 2))

        if spool_srv is not None:
            spool_srv.stop()
            spool_srv = None

        # 4) If no subtitles were available, run VRAM-guarded faster-whisper translate
        if need_asr and asr_wav is not None:
            cues, whisper_model = transcribe_translate_whisper(
                asr_wav, args.source_lang or "auto", args.max_threads, duration_sec
            )
            cue_source = f"whisper:{whisper_model}"
            try:
                asr_wav.unlink(missing_ok=True)
            except OSError:
                pass
        else:
            emit("cues", 45, f"Loaded {len(cues)} English cues ({cue_source})", None, cues=len(cues))

        if not cues:
            raise RuntimeError("No English dialogue cues could be extracted from subtitles or audio")

        # 5) Initialize best working TTS engine and synthesize timed dialogue track
        tts_engine = create_tts_engine(args.tts_engine, args.lang, args.max_threads)
        used_tts = tts_engine.name
        emit("tts", 50, f"Synthesizing {len(cues)} cues with {used_tts}", None, ttsEngine=used_tts)
        dub_wav = build_dialogue_track(cues, duration_sec, tts_engine, tmp_root, args.max_threads)
        tts_engine.close()
        tts_engine = None

        # 6) Mix dubbed speech with sidechain-ducked original BGM/SFX
        emit("mix", 88, "Mixing dubbed dialogue with ducked BGM & SFX", 4)
        mix_dub_with_bgm(orig_wav, dub_wav, out_path, args.max_threads)

        size_bytes = out_path.stat().st_size
        emit(
            "done",
            100,
            f"AI Dub ready ({len(cues)} lines · {used_tts})",
            0,
            output=str(out_path),
            bytes=size_bytes,
            cues=len(cues),
            ttsEngine=used_tts,
            cueSource=cue_source,
            durationSec=round(duration_sec, 2),
        )
        return 0
    except InterruptedError:
        emit("cancelled", 0, "AI Dub job cancelled", None)
        return 130
    except Exception as exc:
        emit("error", 0, str(exc), None)
        return 1
    finally:
        if tts_engine is not None:
            try:
                tts_engine.close()
            except Exception:
                pass
        if spool_srv is not None:
            spool_srv.stop()
        if owns_tmp:
            shutil.rmtree(tmp_root, ignore_errors=True)


def main(argv: Optional[List[str]] = None) -> int:
    signal.signal(signal.SIGTERM, _handle_signal)
    signal.signal(signal.SIGINT, _handle_signal)

    parser = argparse.ArgumentParser(description="Phosphor TV local AI Dub worker")
    parser.add_argument("--probe", action="store_true", help="Print JSON capability probe and exit")
    parser.add_argument("--input", default="", help="Media file path or URL")
    parser.add_argument("--spool-dir", default="", help="Disk spool cache block directory")
    parser.add_argument("--output", default="", help="Destination .m4a file path")
    parser.add_argument("--subtitle", default="", help="Optional VTT/SRT subtitle path")
    parser.add_argument("--lang", default="en", help="Target dub language (default: en)")
    parser.add_argument("--source-lang", default="auto", help="Optional source language hint")
    parser.add_argument("--user-agent", default="", help="HTTP User-Agent for remote media")
    parser.add_argument("--max-threads", type=int, default=4, help="CPU/ffmpeg thread cap (default: 4)")
    parser.add_argument("--tts-engine", default="auto", help="auto|kokoro|edge|sapi|pyttsx3")
    parser.add_argument("--duration-hint", type=float, default=0.0, help="Optional duration hint in seconds")
    parser.add_argument("--temp-dir", default="", help="Optional temp working directory")
    parser.add_argument("--force", action="store_true", help="Regenerate even if output exists")
    args = parser.parse_args(argv)

    if args.probe:
        _configure_process_limits(args.max_threads)
        print(json.dumps(probe_capabilities(), ensure_ascii=False))
        return 0

    if not args.output:
        emit("error", 0, "Missing required --output path")
        return 2

    return run_pipeline(args)


if __name__ == "__main__":
    sys.exit(main())

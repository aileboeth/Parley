//! Claude Code isolated `CLAUDE_CONFIG_DIR` env-block sync (strictly excluding hooks),
//! atomic worktree folder pre-trust helper, official `statusLine` quota cache hook generator,
//! and Parley-managed `--settings` file writer.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::config::{normalize_path, strip_verbatim_prefix, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::models::ClaudeEnvSyncReport;

fn trust_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn statusline_script_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn runtime_settings_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Official `statusLine` hook script (Node.js) that reads Claude Code's stdin JSON payload,
/// extracts `rate_limits.five_hour` / `rate_limits.seven_day`, merges monotonically with
/// `<parley_home>/data/claude-quota-cache.json`, and atomically writes the cache.
pub const CLAUDE_STATUSLINE_SCRIPT_JS: &str = r#"// Managed by Parley: records official Claude Code statusLine rate_limits into Parley's local quota cache.
'use strict';

const fs = require('fs');
const path = require('path');

const JITTER_SEC = 120;

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  try {
    const clean = raw.replace(/^\uFEFF/, '').trim();
    if (!clean) process.exit(0);
    const payload = JSON.parse(clean);
    if (!payload || typeof payload !== 'object') process.exit(0);

    const rl = payload.rate_limits || payload.rateLimits;
    const costObj = payload.cost && typeof payload.cost === 'object' ? payload.cost : null;
    const sid = String(payload.session_id || payload.sessionId || '').trim();
    const instId = String(process.env.PARLEY_CLAUDE_PTY_INSTANCE_ID || '').trim();
    const parseCost = (v) => {
      if (v === null || v === undefined || v === '' || typeof v === 'boolean') return null;
      const n = Number(v);
      if (!Number.isFinite(n) || n < 0) return null;
      return Math.round(n * 1e6) / 1e6;
    };
    const inCost = (sid || instId)
      ? parseCost(
          costObj && costObj.total_cost_usd != null ? costObj.total_cost_usd
            : costObj && costObj.totalCostUSD != null ? costObj.totalCostUSD
            : payload.total_cost_usd != null ? payload.total_cost_usd
            : payload.totalCostUSD
        )
      : null;
    if ((!rl || typeof rl !== 'object') && inCost === null) process.exit(0);

    const normResets = (val) => {
      if (val === null || val === undefined || val === '' || typeof val === 'boolean') return 0;
      if (typeof val === 'number') {
        if (!Number.isFinite(val) || val <= 0) return 0;
        return val > 1e12 ? Math.floor(val / 1000) : Math.floor(val);
      }
      if (typeof val === 'string') {
        const s = val.trim();
        if (!s) return 0;
        const asNum = Number(s);
        if (Number.isFinite(asNum) && asNum > 0) {
          return asNum > 1e12 ? Math.floor(asNum / 1000) : Math.floor(asNum);
        }
        const parsed = Date.parse(s);
        if (Number.isFinite(parsed) && parsed > 0) {
          return Math.floor(parsed / 1000);
        }
      }
      return 0;
    };

    const parseWindow = (obj) => {
      if (!obj || typeof obj !== 'object') return null;
      let pct = null;
      const rawPct = obj.used_percentage != null ? obj.used_percentage : obj.usedPercentage;
      if (rawPct != null && rawPct !== '' && typeof rawPct !== 'boolean') {
        const n = Number(rawPct);
        if (Number.isFinite(n)) {
          pct = Math.max(0, Math.min(100, n));
        }
      }
      if (pct === null && obj.utilization != null && obj.utilization !== '' && typeof obj.utilization !== 'boolean') {
        const n = Number(obj.utilization);
        if (Number.isFinite(n)) {
          if (n <= 0) pct = 0;
          else if (n <= 1) pct = n * 100;
          else pct = Math.min(100, n);
        }
      }
      if (pct === null && String(obj.status || '').toLowerCase() === 'rejected') {
        pct = 100;
      }
      if (pct === null) return null;
      const resets_at = normResets(
        obj.resets_at != null ? obj.resets_at
          : obj.resetsAt != null ? obj.resetsAt
          : obj.reset_at != null ? obj.reset_at
          : obj.resetAt
      );
      return {
        used_percentage: Math.round(pct * 1000) / 1000,
        resets_at,
      };
    };

    const inFive = rl && typeof rl === 'object' ? parseWindow(rl.five_hour || rl.fiveHour) : null;
    const inSeven = rl && typeof rl === 'object' ? parseWindow(rl.seven_day || rl.sevenDay) : null;
    if (!inFive && !inSeven && inCost === null) process.exit(0);

    const cachePath = process.env.PARLEY_CLAUDE_QUOTA_CACHE
      || path.resolve(__dirname, '..', 'data', 'claude-quota-cache.json');
    const nowSec = Math.floor(Date.now() / 1000);
    const nowIso = new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');

    let existing = {};
    let hadExisting = false;
    try {
      const exRaw = fs.readFileSync(cachePath, 'utf8').replace(/^\uFEFF/, '').trim();
      if (exRaw) {
        const parsed = JSON.parse(exRaw);
        if (parsed && typeof parsed === 'object') {
          existing = parsed;
          hadExisting = true;
        }
      }
    } catch (_) {}

    const exObserved = normResets(existing.observed_at);
    const normExistingWin = (ex) => {
      if (!ex || typeof ex !== 'object') return null;
      const rawPct = Number(ex.used_percentage);
      const exPct = Number.isFinite(rawPct) ? Math.max(0, Math.min(100, rawPct)) : 0;
      const exReset = normResets(ex.resets_at);
      const exWinObs = normResets(ex.observed_at) || exObserved;
      const out = { used_percentage: exPct, resets_at: exReset };
      if (exWinObs > 0) out.observed_at = exWinObs;
      return out;
    };

    const mergeWin = (ex, inc, fallbackWindowSec) => {
      const exNorm = normExistingWin(ex);
      if (!inc) return { win: exNorm, changed: false };
      if (!exNorm) {
        return {
          win: { used_percentage: inc.used_percentage, resets_at: inc.resets_at, observed_at: nowSec },
          changed: true,
        };
      }
      const exReset = exNorm.resets_at;
      const exPct = exNorm.used_percentage;
      const exWinObs = exNorm.observed_at || 0;

      if (inc.resets_at > 0 && exReset > 0) {
        if (inc.resets_at + JITTER_SEC < exReset) {
          return { win: exNorm, changed: false };
        }
        if (inc.resets_at > exReset + JITTER_SEC || exReset <= nowSec) {
          return {
            win: { used_percentage: inc.used_percentage, resets_at: inc.resets_at, observed_at: nowSec },
            changed: true,
          };
        }
        const mergedReset = Math.max(exReset, inc.resets_at);
        if (inc.used_percentage > exPct) {
          return {
            win: {
              used_percentage: inc.used_percentage,
              resets_at: mergedReset,
              observed_at: Math.max(exWinObs, nowSec),
            },
            changed: true,
          };
        }
        if (mergedReset > exReset) {
          const w = { used_percentage: exPct, resets_at: mergedReset };
          if (exWinObs > 0) w.observed_at = exWinObs;
          return { win: w, changed: true };
        }
        return { win: exNorm, changed: false };
      }
      if (inc.resets_at === 0 && exReset > 0) {
        if (exReset > nowSec) {
          if (inc.used_percentage > exPct) {
            return {
              win: {
                used_percentage: inc.used_percentage,
                resets_at: exReset,
                observed_at: Math.max(exWinObs, nowSec),
              },
              changed: true,
            };
          }
          return { win: exNorm, changed: false };
        }
        return {
          win: { used_percentage: inc.used_percentage, resets_at: 0, observed_at: nowSec },
          changed: true,
        };
      }
      if (inc.resets_at > 0 && exReset === 0) {
        return {
          win: { used_percentage: inc.used_percentage, resets_at: inc.resets_at, observed_at: nowSec },
          changed: true,
        };
      }
      if (exWinObs > 0 && nowSec >= exWinObs + fallbackWindowSec) {
        return {
          win: { used_percentage: inc.used_percentage, resets_at: 0, observed_at: nowSec },
          changed: true,
        };
      }
      if (inc.used_percentage > exPct) {
        return {
          win: {
            used_percentage: inc.used_percentage,
            resets_at: 0,
            observed_at: Math.max(exWinObs, nowSec),
          },
          changed: true,
        };
      }
      return { win: exNorm, changed: false };
    };

    const fiveRes = mergeWin(existing.five_hour, inFive, 5 * 3600);
    const sevenRes = mergeWin(existing.seven_day, inSeven, 7 * 24 * 3600);

    const sessionCosts = {};
    if (existing.session_costs && typeof existing.session_costs === 'object' && !Array.isArray(existing.session_costs)) {
      for (const [k, v] of Object.entries(existing.session_costs)) {
        const c = parseCost(v);
        if (k && c !== null) sessionCosts[k] = c;
      }
    }
    let costChanged = false;
    if (inCost !== null && sid) {
      const prev = sessionCosts[sid];
      if (prev === undefined || inCost > prev + 1e-9) {
        delete sessionCosts[sid];
        sessionCosts[sid] = inCost;
        costChanged = true;
      } else {
        delete sessionCosts[sid];
        sessionCosts[sid] = prev;
      }
      const keys = Object.keys(sessionCosts);
      let excess = keys.length - 16;
      if (excess > 0) {
        for (const k of keys) {
          if (excess <= 0) break;
          if (k !== sid) {
            delete sessionCosts[k];
            excess -= 1;
            costChanged = true;
          }
        }
      }
    }

    const instanceCosts = {};
    if (existing.instance_costs && typeof existing.instance_costs === 'object' && !Array.isArray(existing.instance_costs)) {
      for (const [k, v] of Object.entries(existing.instance_costs)) {
        const c = parseCost(v);
        if (k && c !== null) instanceCosts[k] = c;
      }
    }
    if (inCost !== null && instId) {
      const prevInst = instanceCosts[instId];
      if (prevInst === undefined || inCost > prevInst + 1e-9) {
        delete instanceCosts[instId];
        instanceCosts[instId] = inCost;
        costChanged = true;
      } else {
        delete instanceCosts[instId];
        instanceCosts[instId] = prevInst;
      }
      const ikeys = Object.keys(instanceCosts);
      let iexcess = ikeys.length - 32;
      if (iexcess > 0) {
        for (const k of ikeys) {
          if (iexcess <= 0) break;
          if (k !== instId) {
            delete instanceCosts[k];
            iexcess -= 1;
            costChanged = true;
          }
        }
      }
    }

    if (hadExisting && !fiveRes.changed && !sevenRes.changed && !costChanged) {
      process.exit(0);
    }

    const inPlan = String(payload.plan || payload.subscription_type || '').trim();
    const topObs = Math.max(
      exObserved,
      (fiveRes.win && fiveRes.win.observed_at) || 0,
      (sevenRes.win && sevenRes.win.observed_at) || 0
    );
    const out = {
      updated_at: nowIso,
      observed_at: topObs,
      source: 'statusline',
      plan: inPlan || String(existing.plan || ''),
    };
    if (fiveRes.win) out.five_hour = fiveRes.win;
    if (sevenRes.win) out.seven_day = sevenRes.win;
    if (Object.keys(sessionCosts).length > 0) out.session_costs = sessionCosts;
    if (Object.keys(instanceCosts).length > 0) out.instance_costs = instanceCosts;

    const dir = path.dirname(cachePath);
    fs.mkdirSync(dir, { recursive: true });
    const tmp = path.join(dir, `.claude-quota-cache.json.tmp.${process.pid}.${Math.random().toString(16).slice(2)}`);
    const body = JSON.stringify(out, null, 2) + '\n';
    fs.writeFileSync(tmp, body, 'utf8');
    const sleepMs = (ms) => {
      try { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); } catch (_) {}
    };
    let moved = false;
    for (let i = 0; i < 5; i++) {
      try {
        fs.renameSync(tmp, cachePath);
        moved = true;
        break;
      } catch (_) {
        if (i < 4) sleepMs(20 * (i + 1));
      }
    }
    if (!moved) {
      try { fs.unlinkSync(tmp); } catch (_) {}
    }
  } catch (_) {}
  process.exit(0);
});
"#;

/// Official `statusLine` hook script (Python 3 fallback).
pub const CLAUDE_STATUSLINE_SCRIPT_PY: &str = r#"# Managed by Parley: records official Claude Code statusLine rate_limits into Parley's local quota cache.
import datetime, json, math, os, sys, time, uuid

JITTER_SEC = 120

def norm_resets(val):
    if val is None or val == "" or isinstance(val, bool):
        return 0
    if isinstance(val, (int, float)):
        f = float(val)
        if not math.isfinite(f) or f <= 0:
            return 0
        return int(f // 1000) if f > 1e12 else int(f)
    if isinstance(val, str):
        s = val.strip()
        if not s:
            return 0
        try:
            f = float(s)
            if math.isfinite(f) and f > 0:
                return int(f // 1000) if f > 1e12 else int(f)
        except Exception:
            pass
        try:
            iso = s[:-1] + "+00:00" if s.endswith(("Z", "z")) else s
            dt = datetime.datetime.fromisoformat(iso)
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=datetime.timezone.utc)
            ts = int(dt.timestamp())
            return ts if ts > 0 else 0
        except Exception:
            return 0
    return 0

def parse_window(obj):
    if not isinstance(obj, dict):
        return None
    pct = None
    raw_pct = obj.get("used_percentage")
    if raw_pct is None:
        raw_pct = obj.get("usedPercentage")
    if raw_pct is not None and raw_pct != "" and not isinstance(raw_pct, bool):
        try:
            n = float(raw_pct)
            if math.isfinite(n):
                pct = max(0.0, min(100.0, n))
        except Exception:
            pass
    if pct is None and obj.get("utilization") is not None and obj.get("utilization") != "" and not isinstance(obj.get("utilization"), bool):
        try:
            n = float(obj.get("utilization"))
            if math.isfinite(n):
                if n <= 0:
                    pct = 0.0
                elif n <= 1.0:
                    pct = n * 100.0
                else:
                    pct = min(100.0, n)
        except Exception:
            pass
    if pct is None and str(obj.get("status") or "").lower() == "rejected":
        pct = 100.0
    if pct is None:
        return None
    raw_reset = obj.get("resets_at")
    if raw_reset is None:
        raw_reset = obj.get("resetsAt")
    if raw_reset is None:
        raw_reset = obj.get("reset_at")
    if raw_reset is None:
        raw_reset = obj.get("resetAt")
    return {
        "used_percentage": round(pct, 3),
        "resets_at": norm_resets(raw_reset),
    }

def main():
    raw = sys.stdin.buffer.read().decode("utf-8", "replace").lstrip("\ufeff").strip()
    if not raw:
        return
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        return
    rl = payload.get("rate_limits") or payload.get("rateLimits")
    sid = str(payload.get("session_id") or payload.get("sessionId") or "").strip()
    inst_id = str(os.environ.get("PARLEY_CLAUDE_PTY_INSTANCE_ID") or "").strip()
    def parse_cost(v):
        if v is None or v == "" or isinstance(v, bool):
            return None
        try:
            n = float(v)
            if not math.isfinite(n) or n < 0:
                return None
            return round(n, 6)
        except Exception:
            return None
    cost_obj = payload.get("cost") if isinstance(payload.get("cost"), dict) else {}
    raw_cost = cost_obj.get("total_cost_usd")
    if raw_cost is None:
        raw_cost = cost_obj.get("totalCostUSD")
    if raw_cost is None:
        raw_cost = payload.get("total_cost_usd")
    if raw_cost is None:
        raw_cost = payload.get("totalCostUSD")
    in_cost = parse_cost(raw_cost) if (sid or inst_id) else None
    if not isinstance(rl, dict) and in_cost is None:
        return
    in_five = parse_window(rl.get("five_hour") or rl.get("fiveHour")) if isinstance(rl, dict) else None
    in_seven = parse_window(rl.get("seven_day") or rl.get("sevenDay")) if isinstance(rl, dict) else None
    if in_five is None and in_seven is None and in_cost is None:
        return

    cache_path = os.environ.get("PARLEY_CLAUDE_QUOTA_CACHE") or os.path.abspath(
        os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "data", "claude-quota-cache.json")
    )
    now_dt = datetime.datetime.now(datetime.timezone.utc)
    now_sec = int(now_dt.timestamp())
    now_iso = now_dt.strftime("%Y-%m-%dT%H:%M:%SZ")

    existing = {}
    had_existing = False
    try:
        with open(cache_path, "r", encoding="utf-8-sig") as f:
            parsed = json.load(f)
            if isinstance(parsed, dict):
                existing = parsed
                had_existing = True
    except Exception:
        pass

    ex_observed = norm_resets(existing.get("observed_at"))

    def norm_existing_win(ex):
        if not isinstance(ex, dict):
            return None
        ex_reset = norm_resets(ex.get("resets_at"))
        try:
            ex_pct = float(ex.get("used_percentage") or 0.0)
            if not math.isfinite(ex_pct):
                ex_pct = 0.0
            else:
                ex_pct = max(0.0, min(100.0, ex_pct))
        except Exception:
            ex_pct = 0.0
        ex_win_obs = norm_resets(ex.get("observed_at")) or ex_observed
        out = {"used_percentage": ex_pct, "resets_at": ex_reset}
        if ex_win_obs > 0:
            out["observed_at"] = ex_win_obs
        return out

    def merge_win(ex, inc, fallback_window_sec):
        ex_norm = norm_existing_win(ex)
        if inc is None:
            return ex_norm, False
        if ex_norm is None:
            return {
                "used_percentage": inc["used_percentage"],
                "resets_at": inc["resets_at"],
                "observed_at": now_sec,
            }, True
        ex_reset = ex_norm["resets_at"]
        ex_pct = ex_norm["used_percentage"]
        ex_win_obs = ex_norm.get("observed_at", 0)

        if inc["resets_at"] > 0 and ex_reset > 0:
            if inc["resets_at"] + JITTER_SEC < ex_reset:
                return ex_norm, False
            if inc["resets_at"] > ex_reset + JITTER_SEC or ex_reset <= now_sec:
                return {
                    "used_percentage": inc["used_percentage"],
                    "resets_at": inc["resets_at"],
                    "observed_at": now_sec,
                }, True
            merged_reset = max(ex_reset, inc["resets_at"])
            if inc["used_percentage"] > ex_pct:
                return {
                    "used_percentage": inc["used_percentage"],
                    "resets_at": merged_reset,
                    "observed_at": max(ex_win_obs, now_sec),
                }, True
            if merged_reset > ex_reset:
                w = {"used_percentage": ex_pct, "resets_at": merged_reset}
                if ex_win_obs > 0:
                    w["observed_at"] = ex_win_obs
                return w, True
            return ex_norm, False
        if inc["resets_at"] == 0 and ex_reset > 0:
            if ex_reset > now_sec:
                if inc["used_percentage"] > ex_pct:
                    return {
                        "used_percentage": inc["used_percentage"],
                        "resets_at": ex_reset,
                        "observed_at": max(ex_win_obs, now_sec),
                    }, True
                return ex_norm, False
            return {
                "used_percentage": inc["used_percentage"],
                "resets_at": 0,
                "observed_at": now_sec,
            }, True
        if inc["resets_at"] > 0 and ex_reset == 0:
            return {
                "used_percentage": inc["used_percentage"],
                "resets_at": inc["resets_at"],
                "observed_at": now_sec,
            }, True
        if ex_win_obs > 0 and now_sec >= ex_win_obs + fallback_window_sec:
            return {
                "used_percentage": inc["used_percentage"],
                "resets_at": 0,
                "observed_at": now_sec,
            }, True
        if inc["used_percentage"] > ex_pct:
            return {
                "used_percentage": inc["used_percentage"],
                "resets_at": 0,
                "observed_at": max(ex_win_obs, now_sec),
            }, True
        return ex_norm, False

    five_hour, fh_changed = merge_win(existing.get("five_hour"), in_five, 5 * 3600)
    seven_day, sd_changed = merge_win(existing.get("seven_day"), in_seven, 7 * 24 * 3600)

    session_costs = {}
    if isinstance(existing.get("session_costs"), dict):
        for k, v in existing["session_costs"].items():
            c = parse_cost(v)
            if k and c is not None:
                session_costs[str(k)] = c
    cost_changed = False
    if in_cost is not None and sid:
        prev = session_costs.get(sid)
        if prev is None or in_cost > prev + 1e-9:
            session_costs.pop(sid, None)
            session_costs[sid] = in_cost
            cost_changed = True
        else:
            session_costs.pop(sid, None)
            session_costs[sid] = prev
        excess = len(session_costs) - 16
        if excess > 0:
            for k in list(session_costs.keys()):
                if excess <= 0:
                    break
                if k != sid:
                    session_costs.pop(k, None)
                    excess -= 1
                    cost_changed = True

    instance_costs = {}
    if isinstance(existing.get("instance_costs"), dict):
        for k, v in existing["instance_costs"].items():
            c = parse_cost(v)
            if k and c is not None:
                instance_costs[str(k)] = c
    if in_cost is not None and inst_id:
        prev_inst = instance_costs.get(inst_id)
        if prev_inst is None or in_cost > prev_inst + 1e-9:
            instance_costs.pop(inst_id, None)
            instance_costs[inst_id] = in_cost
            cost_changed = True
        else:
            instance_costs.pop(inst_id, None)
            instance_costs[inst_id] = prev_inst
        iexcess = len(instance_costs) - 32
        if iexcess > 0:
            for k in list(instance_costs.keys()):
                if iexcess <= 0:
                    break
                if k != inst_id:
                    instance_costs.pop(k, None)
                    iexcess -= 1
                    cost_changed = True

    if had_existing and not fh_changed and not sd_changed and not cost_changed:
        return

    in_plan = str(payload.get("plan") or payload.get("subscription_type") or "").strip()
    top_obs = max(
        ex_observed,
        (five_hour.get("observed_at", 0) if isinstance(five_hour, dict) else 0),
        (seven_day.get("observed_at", 0) if isinstance(seven_day, dict) else 0),
    )
    out = {
        "updated_at": now_iso,
        "observed_at": top_obs,
        "source": "statusline",
        "plan": in_plan or str(existing.get("plan") or ""),
    }
    if five_hour is not None:
        out["five_hour"] = five_hour
    if seven_day is not None:
        out["seven_day"] = seven_day
    if session_costs:
        out["session_costs"] = session_costs
    if instance_costs:
        out["instance_costs"] = instance_costs

    parent = os.path.dirname(cache_path)
    os.makedirs(parent, exist_ok=True)
    tmp = os.path.join(parent, f".claude-quota-cache.json.tmp.{os.getpid()}.{uuid.uuid4().hex}")
    body = json.dumps(out, indent=2) + "\n"
    try:
        with open(tmp, "w", encoding="utf-8", newline="\n") as f:
            f.write(body)
        for i in range(5):
            try:
                os.replace(tmp, cache_path)
                break
            except Exception:
                if i < 4:
                    time.sleep(0.02 * (i + 1))
    finally:
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except Exception:
                pass

if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass
    sys.exit(0)
"#;

/// Official `statusLine` hook script (Windows PowerShell 5.1 fallback).
pub const CLAUDE_STATUSLINE_SCRIPT_PS1: &str = r#"# Managed by Parley: records official Claude Code statusLine rate_limits into Parley's local quota cache.
try {
  $sr = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8)
  $raw = $sr.ReadToEnd()
  $sr.Dispose()
  if ([string]::IsNullOrWhiteSpace($raw)) { exit 0 }
  $clean = $raw.TrimStart([char]0xFEFF).Trim()
  if ([string]::IsNullOrWhiteSpace($clean)) { exit 0 }
  $payload = $clean | ConvertFrom-Json
  if ($null -eq $payload) { exit 0 }

  $JITTER_SEC = [int64]120

  function Get-Prop($obj, [string]$name) {
    if ($null -eq $obj) { return $null }
    $p = $obj.PSObject.Properties[$name]
    if ($null -ne $p) { return $p.Value }
    return $null
  }

  function Parse-Cost($val) {
    if ($null -eq $val -or ($val -is [bool]) -or [string]::IsNullOrWhiteSpace([string]$val)) { return $null }
    $n = 0.0
    if ([double]::TryParse([string]$val, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$n)) {
      if (-not [double]::IsNaN($n) -and -not [double]::IsInfinity($n) -and $n -ge 0.0) {
        return [Math]::Round($n, 6)
      }
    }
    return $null
  }

  $rl = Get-Prop $payload 'rate_limits'
  if ($null -eq $rl) { $rl = Get-Prop $payload 'rateLimits' }
  $sid = ([string](Get-Prop $payload 'session_id')).Trim()
  if ([string]::IsNullOrEmpty($sid)) { $sid = ([string](Get-Prop $payload 'sessionId')).Trim() }
  $instId = ([string]$env:PARLEY_CLAUDE_PTY_INSTANCE_ID).Trim()
  $costObj = Get-Prop $payload 'cost'
  $rawCost = Get-Prop $costObj 'total_cost_usd'
  if ($null -eq $rawCost) { $rawCost = Get-Prop $costObj 'totalCostUSD' }
  if ($null -eq $rawCost) { $rawCost = Get-Prop $payload 'total_cost_usd' }
  if ($null -eq $rawCost) { $rawCost = Get-Prop $payload 'totalCostUSD' }
  $inCost = if ((-not [string]::IsNullOrEmpty($sid)) -or (-not [string]::IsNullOrEmpty($instId))) { Parse-Cost $rawCost } else { $null }
  if ($null -eq $rl -and $null -eq $inCost) { exit 0 }

  function Norm-Resets($val) {
    if ($null -eq $val -or ($val -is [bool])) { return [int64]0 }
    if ($val -is [int] -or $val -is [int64] -or $val -is [double] -or $val -is [decimal]) {
      $d = [double]$val
      if ([double]::IsNaN($d) -or [double]::IsInfinity($d) -or $d -le 0) { return [int64]0 }
      if ($d -gt 1e12) { return [int64][Math]::Floor($d / 1000.0) }
      return [int64][Math]::Floor($d)
    }
    $s = ([string]$val).Trim()
    if ([string]::IsNullOrEmpty($s)) { return [int64]0 }
    $num = 0.0
    if ([double]::TryParse($s, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$num)) {
      if (-not [double]::IsNaN($num) -and -not [double]::IsInfinity($num) -and $num -gt 0) {
        if ($num -gt 1e12) { return [int64][Math]::Floor($num / 1000.0) }
        return [int64][Math]::Floor($num)
      }
      return [int64]0
    }
    $dto = [System.DateTimeOffset]::MinValue
    if ([System.DateTimeOffset]::TryParse($s, [System.Globalization.CultureInfo]::InvariantCulture, [System.Globalization.DateTimeStyles]::AssumeUniversal, [ref]$dto)) {
      $ts = $dto.ToUnixTimeSeconds()
      if ($ts -gt 0) { return [int64]$ts }
    }
    return [int64]0
  }

  function Parse-Window($obj) {
    if ($null -eq $obj) { return $null }
    $pct = $null
    $rawPct = Get-Prop $obj 'used_percentage'
    if ($null -eq $rawPct) { $rawPct = Get-Prop $obj 'usedPercentage' }
    if ($null -ne $rawPct -and -not ($rawPct -is [bool]) -and -not [string]::IsNullOrWhiteSpace([string]$rawPct)) {
      $n = 0.0
      if ([double]::TryParse([string]$rawPct, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$n)) {
        if (-not [double]::IsNaN($n) -and -not [double]::IsInfinity($n)) {
          $pct = [Math]::Max(0.0, [Math]::Min(100.0, $n))
        }
      }
    }
    if ($null -eq $pct) {
      $rawUtil = Get-Prop $obj 'utilization'
      if ($null -ne $rawUtil -and -not ($rawUtil -is [bool]) -and -not [string]::IsNullOrWhiteSpace([string]$rawUtil)) {
        $n = 0.0
        if ([double]::TryParse([string]$rawUtil, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$n)) {
          if (-not [double]::IsNaN($n) -and -not [double]::IsInfinity($n)) {
            if ($n -le 0) { $pct = 0.0 }
            elseif ($n -le 1.0) { $pct = $n * 100.0 }
            else { $pct = [Math]::Min(100.0, $n) }
          }
        }
      }
    }
    if ($null -eq $pct -and ([string](Get-Prop $obj 'status')).ToLowerInvariant() -eq 'rejected') {
      $pct = 100.0
    }
    if ($null -eq $pct) { return $null }
    $rr = Get-Prop $obj 'resets_at'
    if ($null -eq $rr) { $rr = Get-Prop $obj 'resetsAt' }
    if ($null -eq $rr) { $rr = Get-Prop $obj 'reset_at' }
    if ($null -eq $rr) { $rr = Get-Prop $obj 'resetAt' }
    return @{
      used_percentage = [Math]::Round([double]$pct, 3)
      resets_at = (Norm-Resets $rr)
    }
  }

  $fObj = if ($null -ne $rl) { Get-Prop $rl 'five_hour' } else { $null }
  if ($null -eq $fObj -and $null -ne $rl) { $fObj = Get-Prop $rl 'fiveHour' }
  $sObj = if ($null -ne $rl) { Get-Prop $rl 'seven_day' } else { $null }
  if ($null -eq $sObj -and $null -ne $rl) { $sObj = Get-Prop $rl 'sevenDay' }
  $inFive = Parse-Window $fObj
  $inSeven = Parse-Window $sObj
  if ($null -eq $inFive -and $null -eq $inSeven -and $null -eq $inCost) { exit 0 }

  $cachePath = $env:PARLEY_CLAUDE_QUOTA_CACHE
  if ([string]::IsNullOrWhiteSpace($cachePath)) {
    $cachePath = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\data\claude-quota-cache.json'))
  }
  $nowDto = [System.DateTimeOffset]::UtcNow
  $nowSec = [int64]$nowDto.ToUnixTimeSeconds()
  $nowIso = $nowDto.ToString('yyyy-MM-ddTHH:mm:ssZ', [System.Globalization.CultureInfo]::InvariantCulture)

  $existing = $null
  $hadExisting = $false
  if (Test-Path -LiteralPath $cachePath) {
    try {
      $exRaw = [System.IO.File]::ReadAllText($cachePath, [System.Text.Encoding]::UTF8).TrimStart([char]0xFEFF).Trim()
      if (-not [string]::IsNullOrWhiteSpace($exRaw)) {
        $existing = $exRaw | ConvertFrom-Json
        if ($null -ne $existing) { $hadExisting = $true }
      }
    } catch {}
  }

  $exObserved = Norm-Resets (Get-Prop $existing 'observed_at')

  function Norm-ExistingWin($ex) {
    if ($null -eq $ex) { return $null }
    $exPct = 0.0
    try {
      $d = [double](Get-Prop $ex 'used_percentage')
      if (-not [double]::IsNaN($d) -and -not [double]::IsInfinity($d)) {
        $exPct = [Math]::Max(0.0, [Math]::Min(100.0, $d))
      }
    } catch { $exPct = 0.0 }
    $exReset = Norm-Resets (Get-Prop $ex 'resets_at')
    $exWinObs = Norm-Resets (Get-Prop $ex 'observed_at')
    if ($exWinObs -le 0) { $exWinObs = $exObserved }
    $w = [ordered]@{ used_percentage = $exPct; resets_at = $exReset }
    if ($exWinObs -gt 0) { $w['observed_at'] = $exWinObs }
    return $w
  }

  function Merge-Win($ex, $inc, [int64]$fallbackWindowSec) {
    $exNorm = Norm-ExistingWin $ex
    if ($null -eq $inc) {
      return @{ win = $exNorm; changed = $false }
    }
    if ($null -eq $exNorm) {
      return @{
        win = [ordered]@{ used_percentage = [double]$inc.used_percentage; resets_at = [int64]$inc.resets_at; observed_at = $nowSec }
        changed = $true
      }
    }
    $exReset = [int64]$exNorm['resets_at']
    $exPct = [double]$exNorm['used_percentage']
    $exWinObs = [int64]0
    if ($exNorm.Contains('observed_at')) { $exWinObs = [int64]$exNorm['observed_at'] }
    $incReset = [int64]$inc.resets_at
    $incPct = [double]$inc.used_percentage

    if ($incReset -gt 0 -and $exReset -gt 0) {
      if (($incReset + $JITTER_SEC) -lt $exReset) {
        return @{ win = $exNorm; changed = $false }
      }
      if ($incReset -gt ($exReset + $JITTER_SEC) -or $exReset -le $nowSec) {
        return @{
          win = [ordered]@{ used_percentage = $incPct; resets_at = $incReset; observed_at = $nowSec }
          changed = $true
        }
      }
      $mergedReset = [Math]::Max($exReset, $incReset)
      if ($incPct -gt $exPct) {
        return @{
          win = [ordered]@{ used_percentage = $incPct; resets_at = $mergedReset; observed_at = [Math]::Max($exWinObs, $nowSec) }
          changed = $true
        }
      }
      if ($mergedReset -gt $exReset) {
        $w = [ordered]@{ used_percentage = $exPct; resets_at = $mergedReset }
        if ($exWinObs -gt 0) { $w['observed_at'] = $exWinObs }
        return @{ win = $w; changed = $true }
      }
      return @{ win = $exNorm; changed = $false }
    }
    if ($incReset -eq 0 -and $exReset -gt 0) {
      if ($exReset -gt $nowSec) {
        if ($incPct -gt $exPct) {
          return @{
            win = [ordered]@{ used_percentage = $incPct; resets_at = $exReset; observed_at = [Math]::Max($exWinObs, $nowSec) }
            changed = $true
          }
        }
        return @{ win = $exNorm; changed = $false }
      }
      return @{
        win = [ordered]@{ used_percentage = $incPct; resets_at = [int64]0; observed_at = $nowSec }
        changed = $true
      }
    }
    if ($incReset -gt 0 -and $exReset -eq 0) {
      return @{
        win = [ordered]@{ used_percentage = $incPct; resets_at = $incReset; observed_at = $nowSec }
        changed = $true
      }
    }
    if ($exWinObs -gt 0 -and $nowSec -ge ($exWinObs + $fallbackWindowSec)) {
      return @{
        win = [ordered]@{ used_percentage = $incPct; resets_at = [int64]0; observed_at = $nowSec }
        changed = $true
      }
    }
    if ($incPct -gt $exPct) {
      return @{
        win = [ordered]@{ used_percentage = $incPct; resets_at = [int64]0; observed_at = [Math]::Max($exWinObs, $nowSec) }
        changed = $true
      }
    }
    return @{ win = $exNorm; changed = $false }
  }

  $fiveRes = Merge-Win (Get-Prop $existing 'five_hour') $inFive (5 * 3600)
  $sevenRes = Merge-Win (Get-Prop $existing 'seven_day') $inSeven (7 * 24 * 3600)

  $sessionCosts = [ordered]@{}
  $exCosts = Get-Prop $existing 'session_costs'
  if ($exCosts -is [System.Management.Automation.PSCustomObject]) {
    foreach ($p in $exCosts.PSObject.Properties) {
      $c = Parse-Cost $p.Value
      if (-not [string]::IsNullOrEmpty($p.Name) -and $null -ne $c) {
        $sessionCosts[$p.Name] = $c
      }
    }
  }
  $costChanged = $false
  if ($null -ne $inCost -and -not [string]::IsNullOrEmpty($sid)) {
    if (-not $sessionCosts.Contains($sid) -or $inCost -gt ([double]$sessionCosts[$sid] + 1e-9)) {
      if ($sessionCosts.Contains($sid)) { $sessionCosts.Remove($sid) }
      $sessionCosts[$sid] = $inCost
      $costChanged = $true
    } else {
      $prevCost = $sessionCosts[$sid]
      $sessionCosts.Remove($sid)
      $sessionCosts[$sid] = $prevCost
    }
    while ($sessionCosts.Count -gt 16) {
      $removed = $false
      foreach ($k in @($sessionCosts.Keys)) {
        if ($k -ne $sid) {
          $sessionCosts.Remove($k)
          $costChanged = $true
          $removed = $true
          break
        }
      }
      if (-not $removed) { break }
    }
  }

  $instanceCosts = [ordered]@{}
  $exInstCosts = Get-Prop $existing 'instance_costs'
  if ($exInstCosts -is [System.Management.Automation.PSCustomObject]) {
    foreach ($p in $exInstCosts.PSObject.Properties) {
      $c = Parse-Cost $p.Value
      if (-not [string]::IsNullOrEmpty($p.Name) -and $null -ne $c) {
        $instanceCosts[$p.Name] = $c
      }
    }
  }
  if ($null -ne $inCost -and -not [string]::IsNullOrEmpty($instId)) {
    if (-not $instanceCosts.Contains($instId) -or $inCost -gt ([double]$instanceCosts[$instId] + 1e-9)) {
      if ($instanceCosts.Contains($instId)) { $instanceCosts.Remove($instId) }
      $instanceCosts[$instId] = $inCost
      $costChanged = $true
    } else {
      $prevInst = $instanceCosts[$instId]
      $instanceCosts.Remove($instId)
      $instanceCosts[$instId] = $prevInst
    }
    while ($instanceCosts.Count -gt 32) {
      $removed = $false
      foreach ($k in @($instanceCosts.Keys)) {
        if ($k -ne $instId) {
          $instanceCosts.Remove($k)
          $costChanged = $true
          $removed = $true
          break
        }
      }
      if (-not $removed) { break }
    }
  }

  if ($hadExisting -and -not $fiveRes.changed -and -not $sevenRes.changed -and -not $costChanged) { exit 0 }

  $fiveHour = $fiveRes.win
  $sevenDay = $sevenRes.win

  $inPlan = ([string](Get-Prop $payload 'plan')).Trim()
  if ([string]::IsNullOrEmpty($inPlan)) { $inPlan = ([string](Get-Prop $payload 'subscription_type')).Trim() }
  $exPlan = ([string](Get-Prop $existing 'plan')).Trim()
  $plan = if (-not [string]::IsNullOrEmpty($inPlan)) { $inPlan } else { $exPlan }

  $topObs = $exObserved
  if ($null -ne $fiveHour -and $fiveHour.Contains('observed_at')) {
    $topObs = [Math]::Max($topObs, [int64]$fiveHour['observed_at'])
  }
  if ($null -ne $sevenDay -and $sevenDay.Contains('observed_at')) {
    $topObs = [Math]::Max($topObs, [int64]$sevenDay['observed_at'])
  }

  $out = [ordered]@{
    updated_at = $nowIso
    observed_at = $topObs
    source = 'statusline'
    plan = $plan
  }
  if ($null -ne $fiveHour) { $out['five_hour'] = $fiveHour }
  if ($null -ne $sevenDay) { $out['seven_day'] = $sevenDay }
  if ($sessionCosts.Count -gt 0) { $out['session_costs'] = $sessionCosts }
  if ($instanceCosts.Count -gt 0) { $out['instance_costs'] = $instanceCosts }

  $parent = Split-Path -Parent $cachePath
  if (-not [string]::IsNullOrEmpty($parent)) {
    [void][System.IO.Directory]::CreateDirectory($parent)
  }
  $tmp = Join-Path $parent (".claude-quota-cache.json.tmp.$PID." + [Guid]::NewGuid().ToString('N'))
  $body = ($out | ConvertTo-Json -Depth 6) + "`n"
  $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
  [System.IO.File]::WriteAllText($tmp, $body, $utf8NoBom)
  $moved = $false
  for ($i = 0; $i -lt 5; $i++) {
    try {
      if ([System.IO.File]::Exists($cachePath)) {
        [System.IO.File]::Replace($tmp, $cachePath, [NullString]::Value, $true)
      } else {
        [System.IO.File]::Move($tmp, $cachePath)
      }
      $moved = $true
      break
    } catch {
      if ($i -lt 4) { Start-Sleep -Milliseconds (20 * ($i + 1)) }
    }
  }
  if (-not $moved) {
    try { [System.IO.File]::Delete($tmp) } catch {}
  }
} catch {}
exit 0
"#;

/// Dynamically locate the user's source Claude config directory (`CLAUDE_CONFIG_DIR` if set
/// and distinct from Parley's own isolated `claude_home`, else `~/.claude`).
pub fn resolve_source_claude_dir(target_claude_home: &Path) -> Option<PathBuf> {
    let norm_target = normalize_path(target_claude_home);
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if normalize_path(&candidate) != norm_target {
                    return Some(candidate);
                }
            }
        }
    }
    dirs::home_dir().map(|h| h.join(".claude"))
}

/// Resolve the active Claude config directory for the current isolation mode:
/// - `isolate == true`: Parley's isolated `<PARLEY_HOME>/claude-home`.
/// - `isolate == false`: user's own `CLAUDE_CONFIG_DIR` (if set & distinct) or `~/.claude`.
pub fn resolve_active_claude_dir(parley_claude_home: &Path, isolate: bool) -> Option<PathBuf> {
    if isolate {
        Some(parley_claude_home.to_path_buf())
    } else {
        resolve_source_claude_dir(parley_claude_home)
    }
}

fn default_user_claude_settings(target_claude_home: &Path) -> Option<PathBuf> {
    resolve_source_claude_dir(target_claude_home).map(|d| d.join("settings.json"))
}

/// Write `bytes` atomically via sibling temp file + rename ONLY (never falling back to
/// in-place truncating `std::fs::copy`). On persistent Windows sharing contention, removes
/// the temp file and returns an error leaving `target` completely untouched.
pub(crate) fn atomic_write_rename_only(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let tmp_path = target.with_file_name(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp_path, bytes)?;

    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..5 {
        match std::fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
    }

    let _ = std::fs::remove_file(&tmp_path);
    Err(ParleyError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "atomic rename failed")
    })))
}

/// Write `bytes` atomically via sibling temp file + rename (strict rename-only; never
/// truncates the target in place).
pub(crate) fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_rename_only(target, bytes)
}

struct CrossProcessLockFile {
    path: PathBuf,
}

impl Drop for CrossProcessLockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn acquire_cross_process_lock(
    lock_path: &Path,
    max_wait: Duration,
    stale_ttl: Duration,
) -> Result<CrossProcessLockFile> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let deadline = Instant::now() + max_wait;
    let mut attempt: u32 = 0;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "pid={}", std::process::id());
                return Ok(CrossProcessLockFile {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Recover abandoned lockfiles left behind by crashed processes after stale_ttl.
                let is_stale = std::fs::metadata(lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                    .map(|age| age >= stale_ttl)
                    .unwrap_or(false);
                if is_stale {
                    let _ = std::fs::remove_file(lock_path);
                    continue;
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ParleyError::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "Timed out acquiring cross-process lockfile {}",
                            lock_path.display()
                        ),
                    )));
                }
                attempt = attempt.saturating_add(1);
                let step = Duration::from_millis((15 * u64::from(attempt.min(4))).min(60));
                std::thread::sleep(step.min(deadline.saturating_duration_since(now)));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn lexical_clean_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let stripped = strip_verbatim_prefix(abs);
    let mut out = PathBuf::new();
    for comp in stripped.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn format_trust_key_from_path(path: &Path) -> String {
    let mut posix = to_posix_string(&strip_verbatim_prefix(path.to_path_buf()));
    // Normalize Windows drive letter to uppercase when canonicalize did not run or failed.
    let bytes = posix.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' {
        let upper = (bytes[0] as char).to_ascii_uppercase();
        posix.replace_range(0..1, &upper.to_string());
    }
    while posix.len() > 1 && posix.ends_with('/') {
        // Keep drive root like `C:/` intact.
        if posix.len() == 3 && posix.as_bytes()[1] == b':' {
            break;
        }
        posix.pop();
    }
    posix
}

/// Normalize a workspace directory path into Claude's `.claude.json` `projects` key format:
/// forward slashes, no Windows verbatim `\\?\` prefix, uppercase Windows drive letter even
/// when `canonicalize` fails, clean `.`/`..` segments, and no trailing slash (except root).
pub fn claude_trust_project_key(workspace_dir: &Path) -> String {
    let resolved = std::fs::canonicalize(workspace_dir)
        .map(strip_verbatim_prefix)
        .unwrap_or_else(|_| lexical_clean_path(workspace_dir));
    format_trust_key_from_path(&resolved)
}

/// Return all candidate `.claude.json` `projects` keys for `workspace_dir`: the canonicalized
/// key plus the lexical path key whenever they differ (e.g. Windows junctions, directory
/// symlinks, or `subst` drives where `claude.exe`'s `process.cwd()` keeps the lexical path).
pub fn claude_trust_project_keys(workspace_dir: &Path) -> Vec<String> {
    let canonical = claude_trust_project_key(workspace_dir);
    let lexical = format_trust_key_from_path(&lexical_clean_path(workspace_dir));
    let mut keys = vec![canonical.clone()];
    let differs = {
        #[cfg(windows)]
        {
            !lexical.eq_ignore_ascii_case(&canonical)
        }
        #[cfg(not(windows))]
        {
            lexical != canonical
        }
    };
    if differs && !lexical.is_empty() {
        keys.push(lexical);
    }
    keys
}

/// Resolve the `.claude.json` file that Claude Code reads for workspace trust in the given mode:
/// - `isolate == true`: `<parley_claude_home>/.claude.json`
/// - `isolate == false` and an external `CLAUDE_CONFIG_DIR` env var is set (distinct from
///   `parley_claude_home`): `<CLAUDE_CONFIG_DIR>/.claude.json`
/// - otherwise: `<home_dir>/.claude.json` (Claude Code's real default; NOT `~/.claude/.claude.json`).
pub fn resolve_claude_trust_file(parley_claude_home: &Path, isolate: bool) -> Option<PathBuf> {
    if isolate {
        return Some(parley_claude_home.join(".claude.json"));
    }
    let norm_target = normalize_path(parley_claude_home);
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if normalize_path(&candidate) != norm_target {
                    return Some(candidate.join(".claude.json"));
                }
            }
        }
    }
    dirs::home_dir().map(|h| h.join(".claude.json"))
}

const TRUST_FILE_OCC_MAX_ATTEMPTS: usize = 5;
const TRUST_FILE_OCC_RETRY_SLEEP: Duration = Duration::from_millis(30);
const TRUST_FILE_HASH_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustFileStamp {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    content_hash: Option<[u8; 32]>,
}

struct TmpFileGuard(Option<PathBuf>);

impl TmpFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TmpFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn is_transient_sharing_err(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn stat_trust_file(path: &Path) -> Result<Option<(u64, Option<SystemTime>)>> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(ParleyError::InvalidInput(format!(
                    "Expected regular file at {}",
                    path.display()
                )));
            }
            Ok(Some((meta.len(), meta.modified().ok())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn trust_file_stamp_matches(path: &Path, expected: &TrustFileStamp) -> Result<bool> {
    let cur = match stat_trust_file(path) {
        Ok(s) => s,
        Err(ParleyError::Io(e)) if is_transient_sharing_err(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    match (expected.exists, cur) {
        (false, None) => Ok(true),
        (false, Some(_)) | (true, None) => Ok(false),
        (true, Some((cur_len, cur_modified))) => {
            if cur_len != expected.len || cur_modified != expected.modified {
                return Ok(false);
            }
            if let Some(expected_hash) = expected.content_hash {
                let bytes = match std::fs::read(path) {
                    Ok(b) => b,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            || is_transient_sharing_err(&e) =>
                    {
                        return Ok(false);
                    }
                    Err(e) => return Err(e.into()),
                };
                if bytes.len() as u64 != expected.len || sha256_bytes(&bytes) != expected_hash {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

/// Atomically pre-trust `workspace_dir` inside the specified `.claude.json` file at `cfg_path`
/// by setting `projects["<forward-slash-path>"].hasTrustDialogAccepted = true`.
///
/// Safety guarantees:
/// - Acquires both an in-process mutex and a cross-process lockfile (`<cfg_path>.parley.lock`)
///   with stale-TTL recovery and retry backoff.
/// - Captures a pre-read snapshot of `(exists, len, modified, sha256)` and re-verifies it
///   immediately before `rename` (optimistic concurrency control): if an external process (such as
///   `claude.exe` updating `mcpServers` or `numStartups`) modified `cfg_path` during our
///   read-merge-write window, removes `.tmp`, sleeps 30ms, and retries the full read-merge-write
///   loop up to 5 attempts rather than clobbering external writes.
/// - Refuses to overwrite an existing 0-byte / empty file (retries briefly in case another
///   writer is mid-update, then errors instead of wiping `~/.claude.json`).
/// - Uses strict rename-only atomic writes; NEVER truncates `~/.claude.json` in place with
///   `std::fs::copy`.
/// - On Windows, matches existing `projects` entries case-insensitively and pre-trusts both
///   the canonicalized and lexical path keys when they differ (junctions / `subst`).
///
/// Returns `Ok(true)` if the file was updated, `Ok(false)` if already trusted.
pub fn ensure_claude_folder_trusted_at_file(
    cfg_path: &Path,
    workspace_dir: &Path,
) -> Result<bool> {
    ensure_claude_folder_trusted_at_file_with_pre_rename_hook(cfg_path, workspace_dir, |_| {})
}

/// Internal/test entry point for [`ensure_claude_folder_trusted_at_file`] that invokes
/// `before_rename_check(attempt_index)` after staging `.tmp` and immediately before the
/// pre-rename optimistic concurrency check.
#[doc(hidden)]
pub fn ensure_claude_folder_trusted_at_file_with_pre_rename_hook<F>(
    cfg_path: &Path,
    workspace_dir: &Path,
    mut before_rename_check: F,
) -> Result<bool>
where
    F: FnMut(usize),
{
    let _guard = trust_file_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = cfg_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(".claude.json");
    let lock_path = cfg_path.with_file_name(format!("{file_name}.parley.lock"));
    let _cross_lock = acquire_cross_process_lock(
        &lock_path,
        Duration::from_millis(500),
        Duration::from_secs(30),
    )?;

    let keys = claude_trust_project_keys(workspace_dir);

    for occ_attempt in 0..TRUST_FILE_OCC_MAX_ATTEMPTS {
        let mut read_conflict = false;
        let initial_stat = match stat_trust_file(cfg_path) {
            Ok(s) => s,
            Err(ParleyError::Io(e)) if is_transient_sharing_err(&e) => {
                if occ_attempt + 1 < TRUST_FILE_OCC_MAX_ATTEMPTS {
                    std::thread::sleep(TRUST_FILE_OCC_RETRY_SLEEP);
                    continue;
                }
                return Err(ParleyError::Io(e));
            }
            Err(e) => return Err(e),
        };

        let (pre_stamp, mut root_map): (TrustFileStamp, Map<String, Value>) = if initial_stat
            .is_some()
        {
            let mut clean_content = String::new();
            let mut captured_stamp: Option<TrustFileStamp> = None;

            for read_attempt in 0..5 {
                let stat_now = match stat_trust_file(cfg_path) {
                    Ok(s) => s,
                    Err(ParleyError::Io(e)) if is_transient_sharing_err(&e) => {
                        read_conflict = true;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                let Some((pre_len, pre_modified)) = stat_now else {
                    read_conflict = true;
                    break;
                };
                let raw_bytes = match std::fs::read(cfg_path) {
                    Ok(b) => b,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            || is_transient_sharing_err(&e) =>
                    {
                        read_conflict = true;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                if raw_bytes.len() as u64 != pre_len {
                    read_conflict = true;
                    break;
                }
                let raw = std::str::from_utf8(&raw_bytes).map_err(|e| {
                    ParleyError::InvalidInput(format!(
                        "Refusing to overwrite invalid JSON in {}: {}",
                        cfg_path.display(),
                        e
                    ))
                })?;
                let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim();
                if !clean.is_empty() {
                    let content_hash = (raw_bytes.len() <= TRUST_FILE_HASH_MAX_BYTES)
                        .then(|| sha256_bytes(&raw_bytes));
                    captured_stamp = Some(TrustFileStamp {
                        exists: true,
                        len: pre_len,
                        modified: pre_modified,
                        content_hash,
                    });
                    clean_content = clean.to_string();
                    break;
                }
                if read_attempt < 4 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }

            if read_conflict {
                if occ_attempt + 1 < TRUST_FILE_OCC_MAX_ATTEMPTS {
                    std::thread::sleep(TRUST_FILE_OCC_RETRY_SLEEP);
                    continue;
                }
                return Err(ParleyError::Conflict(format!(
                    "Skipped updating {} after {} attempts due to concurrent external modification",
                    cfg_path.display(),
                    TRUST_FILE_OCC_MAX_ATTEMPTS
                )));
            }

            if clean_content.is_empty() {
                return Err(ParleyError::InvalidInput(format!(
                    "Refusing to overwrite existing empty 0-byte file {}",
                    cfg_path.display()
                )));
            }

            let pre_stamp = captured_stamp.expect("captured stamp for non-empty file");
            let val: Value = match serde_json::from_str(&clean_content) {
                Ok(v) => v,
                Err(e) => {
                    if !trust_file_stamp_matches(cfg_path, &pre_stamp).unwrap_or(true)
                        && occ_attempt + 1 < TRUST_FILE_OCC_MAX_ATTEMPTS
                    {
                        std::thread::sleep(TRUST_FILE_OCC_RETRY_SLEEP);
                        continue;
                    }
                    return Err(ParleyError::InvalidInput(format!(
                        "Refusing to overwrite invalid JSON in {}: {}",
                        cfg_path.display(),
                        e
                    )));
                }
            };
            let map = val.as_object().cloned().ok_or_else(|| {
                ParleyError::InvalidInput(format!(
                    "Expected JSON object at root of {}",
                    cfg_path.display()
                ))
            })?;
            (pre_stamp, map)
        } else {
            (
                TrustFileStamp {
                    exists: false,
                    len: 0,
                    modified: None,
                    content_hash: None,
                },
                Map::new(),
            )
        };

        let projects_val = root_map
            .entry("projects".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !projects_val.is_object() {
            *projects_val = Value::Object(Map::new());
        }
        let projects_map = projects_val.as_object_mut().expect("projects object");

        let mut changed = false;
        for target_key in &keys {
            let existing_key: Option<String> = {
                #[cfg(windows)]
                {
                    projects_map
                        .keys()
                        .find(|k| k.eq_ignore_ascii_case(target_key))
                        .cloned()
                }
                #[cfg(not(windows))]
                {
                    projects_map
                        .contains_key(target_key)
                        .then(|| target_key.clone())
                }
            };
            let effective_key = existing_key.unwrap_or_else(|| target_key.clone());
            let proj_val = projects_map
                .entry(effective_key)
                .or_insert_with(|| Value::Object(Map::new()));
            if !proj_val.is_object() {
                *proj_val = Value::Object(Map::new());
            }
            let proj_map = proj_val.as_object_mut().expect("project entry object");
            if proj_map
                .get("hasTrustDialogAccepted")
                .and_then(Value::as_bool)
                != Some(true)
            {
                proj_map.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
                changed = true;
            }
        }

        if !changed {
            return Ok(false);
        }

        let serialized = serde_json::to_string_pretty(&Value::Object(root_map))?;
        let tmp_path = cfg_path.with_file_name(format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::write(&tmp_path, format!("{serialized}\n").as_bytes())?;
        let mut tmp_guard = TmpFileGuard(Some(tmp_path.clone()));

        before_rename_check(occ_attempt);

        if !trust_file_stamp_matches(cfg_path, &pre_stamp)? {
            drop(tmp_guard);
            if occ_attempt + 1 < TRUST_FILE_OCC_MAX_ATTEMPTS {
                std::thread::sleep(TRUST_FILE_OCC_RETRY_SLEEP);
                continue;
            }
            return Err(ParleyError::Conflict(format!(
                "Skipped updating {} after {} attempts due to concurrent external modification",
                cfg_path.display(),
                TRUST_FILE_OCC_MAX_ATTEMPTS
            )));
        }

        match std::fs::rename(&tmp_path, cfg_path) {
            Ok(()) => {
                tmp_guard.disarm();
                return Ok(true);
            }
            Err(e) => {
                drop(tmp_guard);
                if occ_attempt + 1 < TRUST_FILE_OCC_MAX_ATTEMPTS {
                    std::thread::sleep(TRUST_FILE_OCC_RETRY_SLEEP);
                    continue;
                }
                return Err(ParleyError::Io(e));
            }
        }
    }

    Err(ParleyError::Conflict(format!(
        "Skipped updating {} after {} attempts due to concurrent external modification",
        cfg_path.display(),
        TRUST_FILE_OCC_MAX_ATTEMPTS
    )))
}

/// Atomically pre-trust `workspace_dir` inside the `.claude.json` file Claude Code actually reads
/// for the given isolation mode (see [`resolve_claude_trust_file`]).
///
/// Returns `Ok(true)` if updated, `Ok(false)` if already trusted or no trust file path could be resolved.
pub fn ensure_claude_folder_trusted_for_mode(
    parley_claude_home: &Path,
    isolate: bool,
    workspace_dir: &Path,
) -> Result<bool> {
    let Some(cfg_path) = resolve_claude_trust_file(parley_claude_home, isolate) else {
        return Ok(false);
    };
    ensure_claude_folder_trusted_at_file(&cfg_path, workspace_dir)
}

/// Atomically pre-trust `workspace_dir` inside `<claude_home>/.claude.json` by setting
/// `projects["<forward-slash-path>"].hasTrustDialogAccepted = true`.
///
/// Kept backward-compatible for callers/tests targeting an explicit Claude config directory;
/// prefer [`ensure_claude_folder_trusted_for_mode`] when `isolate_claude_home` may be `false`.
pub fn ensure_claude_folder_trusted(claude_home: &Path, workspace_dir: &Path) -> Result<bool> {
    ensure_claude_folder_trusted_at_file(&claude_home.join(".claude.json"), workspace_dir)
}

fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let needs_write = match std::fs::read_to_string(path) {
        Ok(existing) => existing != content,
        Err(_) => true,
    };
    if needs_write {
        atomic_write_file(path, content.as_bytes())?;
    }
    Ok(())
}

fn is_windows_store_python_stub(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.components().any(|c| {
            c.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case("WindowsApps")
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn find_non_stub_python() -> Option<PathBuf> {
    for bin in ["python3", "python"] {
        if let Ok(iter) = which::which_all(bin) {
            for cand in iter {
                if !is_windows_store_python_stub(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn needs_shell_quoting(s: &str) -> bool {
    s.is_empty()
        || s.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t'
                    | '"'
                    | '\''
                    | '&'
                    | '('
                    | ')'
                    | '^'
                    | ';'
                    | '|'
                    | '<'
                    | '>'
                    | '%'
                    | '!'
                    | '$'
                    | '`'
            )
        })
}

#[cfg(windows)]
fn windows_short_path(path: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetShortPathNameW(
            lpsz_short_path: *const u16,
            lpsz_long_path: *mut u16,
            cch_buffer: u32,
        ) -> u32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
    if written == 0 || written >= needed {
        return None;
    }
    let os = OsString::from_wide(&buf[..written as usize]);
    Some(strip_verbatim_prefix(PathBuf::from(os)))
}

fn bare_python_name_matching(py_bin: &Path) -> Option<&'static str> {
    let target = normalize_path(py_bin);
    for bin in ["python3", "python"] {
        if let Ok(resolved) = which::which(bin) {
            if !is_windows_store_python_stub(&resolved) {
                let resolved_norm = normalize_path(&resolved);
                let matches = {
                    #[cfg(windows)]
                    {
                        to_posix_string(&resolved_norm)
                            .eq_ignore_ascii_case(&to_posix_string(&target))
                    }
                    #[cfg(not(windows))]
                    {
                        resolved_norm == target
                    }
                };
                if matches {
                    return Some(bin);
                }
            }
        }
    }
    None
}

/// Format a Python hook command that executes cleanly under both Windows `cmd.exe /c` (and
/// `cmd.exe /d /s /c "..."`) and POSIX `sh -c` even when paths contain spaces or shell
/// metacharacters.
pub fn format_python_hook_command(py_bin: &Path, script: &Path) -> String {
    let py_posix = to_posix_string(&normalize_path(py_bin));
    let script_posix = to_posix_string(&normalize_path(script));
    if !needs_shell_quoting(&py_posix) {
        return format!("{py_posix} \"{script_posix}\"");
    }
    #[cfg(windows)]
    {
        if let Some(short) = windows_short_path(py_bin) {
            let short_posix = to_posix_string(&short);
            if !needs_shell_quoting(&short_posix) {
                return format!("{short_posix} \"{script_posix}\"");
            }
        }
        if let Some(bare) = bare_python_name_matching(py_bin) {
            return format!("{bare} \"{script_posix}\"");
        }
        // Starts with `call` (not `"`) so Windows `cmd.exe /c` never strips the outer quotes
        // around the spaced executable and script paths, and works identically under both
        // `cmd.exe /c <cmd>` and Node's `cmd.exe /d /s /c "<cmd>"`.
        format!("call \"{py_posix}\" \"{script_posix}\"")
    }
    #[cfg(not(windows))]
    {
        if let Some(bare) = bare_python_name_matching(py_bin) {
            return format!("{bare} \"{script_posix}\"");
        }
        format!("\"{py_posix}\" \"{script_posix}\"")
    }
}

/// Materialize Parley's official Claude Code `statusLine` hook script under `<parley_home>/hooks/`
/// (preferring `node`, falling back to non-stub `python3`/`python`, then `powershell.exe`) and
/// return the command string suitable for Claude Code's `settings.json`
/// `{"statusLine": {"type": "command", "command": "..."}}`.
///
/// The generated script reads UTF-8 JSON from stdin, extracts `rate_limits.five_hour` and
/// `rate_limits.seven_day`, merges monotonically with `<parley_home>/data/claude-quota-cache.json`,
/// and atomically writes the updated cache while never failing loudly or printing output.
pub fn ensure_claude_statusline_script(parley_home: &Path) -> Result<String> {
    let _guard = statusline_script_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let hooks_dir = parley_home.join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let cmd = if which::which("node").is_ok() {
        let script = hooks_dir.join("claude-statusline-quota.js");
        write_if_changed(&script, CLAUDE_STATUSLINE_SCRIPT_JS)?;
        format!("node \"{}\"", to_posix_string(&normalize_path(&script)))
    } else if let Some(py_bin) = find_non_stub_python() {
        let script = hooks_dir.join("claude-statusline-quota.py");
        write_if_changed(&script, CLAUDE_STATUSLINE_SCRIPT_PY)?;
        format_python_hook_command(&py_bin, &script)
    } else {
        let script = hooks_dir.join("claude-statusline-quota.ps1");
        write_if_changed(&script, CLAUDE_STATUSLINE_SCRIPT_PS1)?;
        format!(
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"",
            to_posix_string(&normalize_path(&script))
        )
    };
    Ok(cmd)
}

/// Sync ONLY the `env` block from `~/.claude/settings.json` (or `CLAUDE_CONFIG_DIR/settings.json`)
/// into isolated `claude-home`.
///
/// - Never copies `hooks` (prevents headless turns from firing desktop notification hooks).
/// - Never copies OAuth credentials or `.claude.json`.
pub fn sync_claude_env_block(
    claude_home: &Path,
    user_claude_settings: Option<&Path>,
) -> ClaudeEnvSyncReport {
    let src = user_claude_settings
        .map(PathBuf::from)
        .or_else(|| default_user_claude_settings(claude_home));
    let _ = std::fs::create_dir_all(claude_home);
    let dst = claude_home.join("settings.json");

    let src_env: Option<Map<String, Value>> = src
        .as_deref()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean).ok()
        })
        .and_then(|val| val.get("env").and_then(|v| v.as_object()).cloned());

    let mut dst_map: Map<String, Value> = if dst.is_file() {
        std::fs::read_to_string(&dst)
            .ok()
            .and_then(|raw| {
                let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
                serde_json::from_str::<Value>(clean).ok()
            })
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    } else {
        Map::new()
    };

    let mut changed = false;
    match &src_env {
        Some(env_obj) if !env_obj.is_empty() => {
            let new_val = Value::Object(env_obj.clone());
            if dst_map.get("env") != Some(&new_val) {
                dst_map.insert("env".to_string(), new_val);
                changed = true;
            }
        }
        _ => {
            if dst_map.remove("env").is_some() {
                changed = true;
            }
        }
    }

    if let Some(hooks) = dst_map.get("hooks") {
        let non_empty = hooks
            .as_object()
            .map(|m| !m.is_empty())
            .unwrap_or(true);
        if non_empty {
            dst_map.insert("hooks".to_string(), Value::Object(Map::new()));
            changed = true;
        }
    }

    if changed || !dst.is_file() {
        if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(dst_map)) {
            let _ = atomic_write_file(&dst, format!("{serialized}\n").as_bytes());
        }
    }

    let mut synced_env_keys: Vec<String> = src_env
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    synced_env_keys.sort();

    ClaudeEnvSyncReport {
        synced_env_keys,
        settings_path: dst.to_string_lossy().to_string(),
        changed,
    }
}

/// Materialize a Parley-managed `--settings` JSON file for System Default Claude turns
/// (paired with `--setting-sources ""`).
///
/// Copies ONLY safe runtime keys (`env`, `model`, `modelSettings`, `apiKeyHelper`,
/// `awsAuthRefresh`, `awsCredentialExport`, `forceLoginMethod`, `forceLoginOrgUUID`) from the
/// user's `~/.claude/settings.json` (or `CLAUDE_CONFIG_DIR/settings.json`), strictly excluding
/// user `hooks`, `enabledPlugins`, and MCP servers so headless Parley turns never trigger
/// desktop notification hooks. When `readonly_guard_cmd` is provided, attaches Parley's own
/// cache-stable `PreToolUse` read-only guard hook.
pub fn write_claude_runtime_settings(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    readonly_guard_cmd: Option<&str>,
) -> Result<ClaudeEnvSyncReport> {
    write_claude_runtime_settings_with_hook(
        dest_path,
        target_claude_home,
        user_claude_settings,
        readonly_guard_cmd
            .map(|cmd| ("Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell", cmd)),
    )
}

/// Generalized variant of [`write_claude_runtime_settings`] allowing an arbitrary
/// `PreToolUse` `(matcher, command)` pair (e.g. `Bash|PowerShell` for `SafeWrite` mode).
pub fn write_claude_runtime_settings_with_hook(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    pre_tool_use_hook: Option<(&str, &str)>,
) -> Result<ClaudeEnvSyncReport> {
    write_claude_runtime_settings_with_options(
        dest_path,
        target_claude_home,
        user_claude_settings,
        pre_tool_use_hook,
        false,
    )
}

/// Optional Parley-managed extras attached to a generated Claude `--settings` JSON file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaudeManagedSettingsExtras<'a> {
    pub status_line_command: Option<&'a str>,
    pub stop_hook_command: Option<&'a str>,
    /// `hooks.PermissionRequest`: answers the few prompts Claude Code still shows under
    /// `--dangerously-skip-permissions` (nobody can click them inside Parley).
    pub permission_request_hook_command: Option<&'a str>,
    /// When `true`, emit `"skipDangerousModePermissionPrompt": true` in Parley's managed
    /// `--settings` file so interactive ConPTY launches with `--dangerously-skip-permissions`
    /// never block on `"Yes, I accept"` (never mutating the user's `~/.claude/settings.json`).
    pub skip_dangerous_mode_permission_prompt: bool,
}

/// Full variant of [`write_claude_runtime_settings_with_hook`] that optionally preserves the user's
/// `enabledPlugins`, `skillOverrides`, and `autoMode` keys (while still stripping user `hooks` so
/// headless Parley turns never fire desktop notification hooks and repo hooks stay blocked).
pub fn write_claude_runtime_settings_with_options(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    pre_tool_use_hook: Option<(&str, &str)>,
    include_user_plugins_and_skills: bool,
) -> Result<ClaudeEnvSyncReport> {
    write_claude_runtime_settings_full(
        dest_path,
        target_claude_home,
        user_claude_settings,
        pre_tool_use_hook,
        include_user_plugins_and_skills,
        ClaudeManagedSettingsExtras::default(),
    )
}

/// Extended variant of [`write_claude_runtime_settings_with_options`] that also attaches optional
/// Parley-managed `statusLine` and `hooks.Stop` entries without clobbering `hooks.PreToolUse`.
pub fn write_claude_runtime_settings_full(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    pre_tool_use_hook: Option<(&str, &str)>,
    include_user_plugins_and_skills: bool,
    extras: ClaudeManagedSettingsExtras<'_>,
) -> Result<ClaudeEnvSyncReport> {
    let _rt_guard = runtime_settings_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let src = user_claude_settings
        .map(PathBuf::from)
        .or_else(|| default_user_claude_settings(target_claude_home));

    let src_obj: Option<Map<String, Value>> = src
        .as_deref()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean).ok()
        })
        .and_then(|val| val.as_object().cloned());

    let mut out_map = Map::new();
    let mut synced_env_keys: Vec<String> = Vec::new();
    let disable_all_hooks = src_obj
        .as_ref()
        .and_then(|obj| obj.get("disableAllHooks"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let has_managed_hooks = pre_tool_use_hook.is_some()
        || extras
            .stop_hook_command
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        || extras
            .permission_request_hook_command
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());

    if let Some(obj) = src_obj {
        if let Some(env_obj) = obj.get("env").and_then(Value::as_object) {
            if !env_obj.is_empty() {
                synced_env_keys = env_obj.keys().cloned().collect();
                synced_env_keys.sort();
                out_map.insert("env".to_string(), Value::Object(env_obj.clone()));
            }
        }
        for key in [
            "model",
            "modelSettings",
            "availableModels",
            "effortLevel",
            "apiKeyHelper",
            "awsAuthRefresh",
            "awsCredentialExport",
            "forceLoginMethod",
            "forceLoginOrgUUID",
        ] {
            if let Some(v) = obj.get(key) {
                if !v.is_null() {
                    out_map.insert(key.to_string(), v.clone());
                }
            }
        }
        if include_user_plugins_and_skills {
            for key in ["enabledPlugins", "skillOverrides", "autoMode"] {
                // When user disabled all hooks and Parley must set `disableAllHooks: false`
                // solely for Parley's managed security/Stop hooks, do not copy `enabledPlugins`
                // so disabled plugin hooks cannot be silently re-enabled.
                if key == "enabledPlugins" && disable_all_hooks && has_managed_hooks {
                    continue;
                }
                if let Some(v) = obj.get(key) {
                    if !v.is_null() {
                        out_map.insert(key.to_string(), v.clone());
                    }
                }
            }
        }
    }

    let mut hooks_map = Map::new();
    if let Some((matcher, guard_cmd)) = pre_tool_use_hook {
        hooks_map.insert(
            "PreToolUse".to_string(),
            json!([
                {
                    "matcher": matcher,
                    "hooks": [
                        {
                            "type": "command",
                            "command": guard_cmd,
                            "timeout": 10
                        }
                    ]
                }
            ]),
        );
    }
    if let Some(stop_cmd) = extras
        .stop_hook_command
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        hooks_map.insert(
            "Stop".to_string(),
            json!([
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": stop_cmd,
                            "timeout": 10
                        }
                    ]
                }
            ]),
        );
    }
    if let Some(permission_cmd) = extras
        .permission_request_hook_command
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        hooks_map.insert(
            "PermissionRequest".to_string(),
            json!([
                {
                    "matcher": "*",
                    "hooks": [
                        {
                            "type": "command",
                            "command": permission_cmd,
                            "timeout": 10
                        }
                    ]
                }
            ]),
        );
    }
    out_map.insert("hooks".to_string(), Value::Object(hooks_map));
    if has_managed_hooks {
        // Keep Parley's managed security `PreToolUse` guard and `Stop` hook functional.
        // Callers pair this with `--setting-sources ""` when `user_claude_hooks_disabled` is
        // true so user-disabled hooks in `~/.claude/settings.json` are never re-enabled.
        out_map.insert("disableAllHooks".to_string(), Value::Bool(false));
    } else if disable_all_hooks {
        out_map.insert("disableAllHooks".to_string(), Value::Bool(true));
    }

    if extras.skip_dangerous_mode_permission_prompt {
        out_map.insert(
            "skipDangerousModePermissionPrompt".to_string(),
            Value::Bool(true),
        );
    }

    if !disable_all_hooks {
        if let Some(status_cmd) = extras
            .status_line_command
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out_map.insert(
                "statusLine".to_string(),
                json!({
                    "type": "command",
                    "command": status_cmd
                }),
            );
        }
    }

    let serialized = format!("{}\n", serde_json::to_string_pretty(&Value::Object(out_map))?);
    let needs_write = match std::fs::read_to_string(dest_path) {
        Ok(existing) => existing != serialized,
        Err(_) => true,
    };
    if needs_write {
        atomic_write_file(dest_path, serialized.as_bytes())?;
    }

    Ok(ClaudeEnvSyncReport {
        synced_env_keys,
        settings_path: dest_path.to_string_lossy().to_string(),
        changed: needs_write,
    })
}

fn is_truthy_flag(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn is_non_empty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn env_map_has_claude_auth(env: &Map<String, Value>) -> bool {
    for (k, v) in env {
        let Some(s) = v.as_str() else { continue };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
            || k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")
            || k.eq_ignore_ascii_case("AWS_BEARER_TOKEN_BEDROCK")
        {
            return true;
        }
        if (k.eq_ignore_ascii_case("CLAUDE_CODE_USE_BEDROCK")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_VERTEX")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_FOUNDRY"))
            && is_truthy_flag(trimmed)
        {
            return true;
        }
    }
    false
}

/// Returns `true` if the current process environment already supplies Anthropic / cloud provider auth.
pub fn has_claude_env_auth() -> bool {
    for (k, v) in std::env::vars() {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
            || k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")
            || k.eq_ignore_ascii_case("AWS_BEARER_TOKEN_BEDROCK")
        {
            return true;
        }
        if (k.eq_ignore_ascii_case("CLAUDE_CODE_USE_BEDROCK")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_VERTEX")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_FOUNDRY"))
            && is_truthy_flag(trimmed)
        {
            return true;
        }
    }
    false
}

fn credentials_file_has_auth(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    if let Some(oauth) = val.get("claudeAiOauth").and_then(Value::as_object) {
        if is_non_empty_str(oauth.get("accessToken")) || is_non_empty_str(oauth.get("refreshToken"))
        {
            return true;
        }
    }
    is_non_empty_str(val.get("apiKey"))
        || is_non_empty_str(val.get("accessToken"))
        || is_non_empty_str(val.get("oauthToken"))
}

fn claude_global_json_has_auth(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    if let Some(acct) = val.get("oauthAccount").and_then(Value::as_object) {
        if is_non_empty_str(acct.get("accountUuid"))
            || is_non_empty_str(acct.get("emailAddress"))
            || is_non_empty_str(acct.get("organizationUuid"))
        {
            return true;
        }
    }
    is_non_empty_str(val.get("primaryApiKey"))
}

/// Strict fallback check whether `claude_dir` holds real Claude Code login credentials,
/// account metadata, or API/cloud provider configuration.
///
/// Unlike a naive file-existence check, a bare `.claude.json` created solely for folder trust
/// (`{"projects": {...}}`) returns `false` so Parley never reports a false-positive login.
pub fn is_claude_dir_authenticated(claude_dir: &Path, is_isolated: bool) -> bool {
    if !claude_dir.is_dir() {
        return false;
    }
    if credentials_file_has_auth(&claude_dir.join(".credentials.json")) {
        return true;
    }
    if claude_global_json_has_auth(&claude_dir.join(".claude.json")) {
        return true;
    }
    if !is_isolated {
        if let Some(home) = dirs::home_dir() {
            if claude_global_json_has_auth(&home.join(".claude.json")) {
                return true;
            }
        }
    }
    let settings = claude_dir.join("settings.json");
    if settings.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&settings) {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(clean) {
                if is_non_empty_str(val.get("apiKeyHelper")) {
                    return true;
                }
                if let Some(env) = val.get("env").and_then(Value::as_object) {
                    if env_map_has_claude_auth(env) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Sanitized, non-secret model and effort preferences read from Claude Code's `settings.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClaudeUserSettingsMeta {
    pub configured_model: String,
    pub effort_level: String,
    pub available_models: Vec<String>,
    pub model_effort_levels: BTreeMap<String, String>,
    pub disable_all_hooks: bool,
}

impl ClaudeUserSettingsMeta {
    /// Resolve the effective configured effort level, preferring top-level `effortLevel`
    /// and falling back to `modelSettings.<model>.effortLevel`.
    pub fn effective_effort(&self, resolved_model_id: Option<&str>) -> String {
        if !self.effort_level.is_empty() {
            return self.effort_level.clone();
        }
        if let Some(rid) = resolved_model_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(rid))
            {
                return eff.clone();
            }
        }
        let cfg_model = self.configured_model.trim();
        if !cfg_model.is_empty() {
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(cfg_model))
            {
                return eff.clone();
            }
            let alias = cfg_model.to_ascii_lowercase();
            let prefix = format!("claude-{alias}-");
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .rev()
                .find(|(k, _)| k.to_ascii_lowercase().starts_with(&prefix))
            {
                return eff.clone();
            }
        }
        String::new()
    }
}

/// Read ONLY sanitized non-secret model/effort settings (`model`, `effortLevel`,
/// `availableModels`, `modelSettings.<id>.effortLevel`) from a Claude `settings.json` file.
/// Never reads `env`, tokens, credentials, or hooks.
pub fn inspect_claude_user_settings(settings_path: Option<&Path>) -> ClaudeUserSettingsMeta {
    let Some(path) = settings_path else {
        return ClaudeUserSettingsMeta::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ClaudeUserSettingsMeta::default();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return ClaudeUserSettingsMeta::default();
    };
    let Some(obj) = val.as_object() else {
        return ClaudeUserSettingsMeta::default();
    };

    let configured_model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let effort_level = obj
        .get("effortLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let mut available_models = Vec::new();
    if let Some(arr) = obj.get("availableModels").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !available_models
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(s))
                {
                    available_models.push(s.to_string());
                }
            }
        }
    }

    let mut model_effort_levels = BTreeMap::new();
    if let Some(ms) = obj.get("modelSettings").and_then(Value::as_object) {
        for (model_id, entry) in ms {
            if let Some(eff) = entry
                .as_object()
                .and_then(|e| e.get("effortLevel"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                model_effort_levels.insert(model_id.trim().to_string(), eff.to_string());
            }
        }
    }

    let disable_all_hooks = obj
        .get("disableAllHooks")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    ClaudeUserSettingsMeta {
        configured_model,
        effort_level,
        available_models,
        model_effort_levels,
        disable_all_hooks,
    }
}

/// Returns `true` when the active user Claude `settings.json` explicitly sets
/// `"disableAllHooks": true` (so callers pairing `--setting-sources user` with Parley's
/// managed hooks can drop `"user"` from `--setting-sources` instead of re-enabling
/// user-disabled hooks).
pub fn user_claude_hooks_disabled(cfg: &ParleyConfig) -> bool {
    if cfg.isolate_claude_home {
        return false;
    }
    let settings_path = default_user_claude_settings(&cfg.claude_home());
    inspect_claude_user_settings(settings_path.as_deref()).disable_all_hooks
}

/// Best-effort check whether isolated `claude-home` has real login credentials or relay env config.
pub fn is_claude_home_initialized(claude_home: &Path) -> bool {
    is_claude_dir_authenticated(claude_home, true)
}

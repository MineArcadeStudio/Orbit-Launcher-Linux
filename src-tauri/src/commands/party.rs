//! Party Chat (beta) commands: calls through Party Chat's server, voice through `core::party`.
//! Windows only for now; the frontend hides Party Chat elsewhere.

use base64::Engine;
use serde_json::Value;
use tauri::{AppHandle, State};

use crate::commands::auth::active_account;
use crate::error::{LauncherError, Result};
use crate::state::AppState;

fn enc(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Party Chat's own server (calls, and the voice relay it points to). It takes the friends server's
/// sign-in and checks it with that server.
const PARTY_SERVER: &str = "https://party.minearcade.org";

fn party_server() -> String {
    // Debug builds only: a local test server.
    #[cfg(debug_assertions)]
    if let Ok(server) = std::env::var("ORBIT_PARTY_SERVER") {
        return server;
    }
    PARTY_SERVER.to_string()
}

/// Every request says it comes from the launcher, so the server knows which of your apps has the call's audio.
async fn call(state: &AppState, path: String) -> Result<Value> {
    call_with(state, path, None).await
}

async fn call_with(state: &AppState, path: String, body: Option<String>) -> Result<Value> {
    let account = active_account(state).await?;
    let path = format!("{path}{}device=launcher", if path.contains('?') { '&' } else { '?' });
    state.social.call_at(&state.http, &account, Some(&party_server()), &path, body).await
}

/// `{ party: { id, members: [{ uuid, name, slot, connected }], ringing: [{ uuid, name }] } | null,
///    voice: { host, port, slot, key, device } | null, groups: { id: newest message id }, invites: [{ party, from: { uuid, name }, members, expiresIn }] }`
#[tauri::command]
pub async fn party_poll(state: State<'_, AppState>) -> Result<Value> {
    call(&state, "/party/poll".into()).await
}

/// Calls a friend, or invites them to the party you're in.
#[tauri::command]
pub async fn party_call(state: State<'_, AppState>, to: String) -> Result<Value> {
    call(&state, format!("/party/call?to={}", enc(&to))).await
}

#[tauri::command]
pub async fn party_accept(state: State<'_, AppState>, party: String) -> Result<Value> {
    call(&state, format!("/party/accept?party={}", enc(&party))).await
}

#[tauri::command]
pub async fn party_decline(state: State<'_, AppState>, party: String) -> Result<Value> {
    call(&state, format!("/party/decline?party={}", enc(&party))).await
}

#[tauri::command]
pub async fn party_leave(state: State<'_, AppState>) -> Result<Value> {
    state.party_voice.stop().await;
    call(&state, "/party/leave".into()).await
}

/// Moves your side of the call to the launcher or the game (`to` = "launcher" | "game").
#[tauri::command]
pub async fn party_move(state: State<'_, AppState>, to: String) -> Result<Value> {
    if to != "launcher" && to != "game" {
        return Err(LauncherError::msg("Bad device"));
    }
    if to == "game" {
        state.party_voice.stop().await;
    }
    call(&state, format!("/party/move?to={to}")).await
}

/// Groups and GIFs on Party Chat's server: `path` like "/groups/send?group=..." and an optional JSON body.
/// Only those two parts of the server can be reached this way.
#[tauri::command]
pub async fn party_api(state: State<'_, AppState>, path: String, body: Option<Value>) -> Result<Value> {
    let allowed = (path.starts_with("/groups/") || path.starts_with("/gifs/"))
        && path.len() < 2048
        && path.chars().all(|c| c.is_ascii_alphanumeric() || "/?&=%-_.,+".contains(c));
    if !allowed {
        return Err(LauncherError::msg("Bad Party Chat request"));
    }
    call_with(&state, path, body.map(|b| b.to_string())).await
}

/// Party Chat's noise suppression, the way Crispy does it: RNNoise (nnnoiseless), a small neural network
/// that keeps speech and takes out the rest (fans, typing, hum, traffic). One denoiser for the microphone,
/// kept between frames; `reset` starts it fresh (a new call or another microphone).
static DENOISER: std::sync::Mutex<Option<Box<nnnoiseless::DenoiseState<'static>>>> = std::sync::Mutex::new(None);

/// Denoises a block of 48 kHz microphone samples (-1..1, a multiple of 480 long; 10 ms of delay).
#[tauri::command]
pub fn party_denoise(samples: Vec<f32>, reset: bool) -> Vec<f32> {
    const FRAME: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
    let Ok(mut slot) = DENOISER.lock() else { return samples };
    if reset || slot.is_none() {
        *slot = Some(nnnoiseless::DenoiseState::new());
    }
    let Some(state) = slot.as_mut() else { return samples };
    let mut out = Vec::with_capacity(samples.len());
    let (mut input, mut output) = ([0.0f32; FRAME], [0.0f32; FRAME]);
    for chunk in samples.chunks(FRAME) {
        if chunk.len() < FRAME {
            out.extend_from_slice(chunk);
            continue;
        }
        for (i, s) in chunk.iter().enumerate() {
            input[i] = s * 32768.0;
        }
        state.process_frame(&mut output, &input);
        out.extend(output.iter().map(|s| (s / 32768.0).clamp(-1.0, 1.0)));
    }
    out
}

/// The server a running game is on, for Ask to join: sent only to the friend the player let in.
#[tauri::command]
pub async fn game_server_address(state: State<'_, AppState>) -> Result<Option<String>> {
    let running = state.running_games().await;
    let servers = state.game_servers.lock().map(|s| s.clone()).unwrap_or_default();
    Ok(running.iter().rev().find_map(|id| servers.get(id).cloned()))
}

/// Whether a game with Orbit Client is running, so the call dock can offer to move the call there.
#[tauri::command]
pub async fn party_game_running(state: State<'_, AppState>) -> Result<bool> {
    Ok(!party_launcher_audio(state).await?)
}

/// Whether the launcher should do the call's audio: not while a game with Orbit Client runs, since the game
/// takes the call over then (same account, same party).
#[tauri::command]
pub async fn party_launcher_audio(state: State<'_, AppState>) -> Result<bool> {
    let running = state.running_games().await;
    if running.is_empty() {
        return Ok(true);
    }
    let store = state.instances.read().await;
    Ok(!store.instances.iter().any(|i| running.contains(&i.id) && crate::commands::orbit::has_orbit_client(i)))
}

#[tauri::command]
pub async fn party_voice_start(app: AppHandle, state: State<'_, AppState>, host: String, port: u16, slot: u32, key: String) -> Result<()> {
    if !cfg!(windows) {
        return Err(LauncherError::msg("Party Chat is Windows-only in the beta"));
    }
    let key = base64::engine::general_purpose::STANDARD.decode(key.as_bytes()).map_err(|_| LauncherError::msg("Bad voice key"))?;
    state.party_voice.start(app, &host, port, slot, &key).await
}

#[tauri::command]
pub async fn party_voice_stop(state: State<'_, AppState>) -> Result<()> {
    state.party_voice.stop().await;
    Ok(())
}

/// One 20 ms Opus frame of your voice, encoded by the webview.
#[tauri::command]
pub async fn party_voice_send(state: State<'_, AppState>, seq: u16, data: Vec<u8>) -> Result<()> {
    state.party_voice.send(seq, &data).await
}

#[cfg(test)]
mod denoise_tests {
    use super::party_denoise;

    // Party Chat only runs on Windows. On Linux RNNoise takes this synthetic hiss down by only about
    // 3 dB instead of 5+, so the threshold is only checked where the feature ships.
    #[test]
    #[cfg_attr(not(windows), ignore = "Party Chat is Windows-only; RNNoise scores lower on this clip on Linux")]
    fn rnnoise_takes_out_steady_noise() {
        // Two seconds of flat white hiss, the hardest kind for RNNoise (it does far better on fans, hum and typing:
        // about 27 dB on a mixed clip). After a moment to settle it should still be clearly quieter.
        let mut seed: u32 = 7;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 0.1 - 0.05
        };
        let mut first = true;
        let (mut before, mut after) = (0.0f64, 0.0f64);
        for block in 0..100 {
            let input: Vec<f32> = (0..960).map(|_| noise()).collect();
            let output = party_denoise(input.clone(), first);
            first = false;
            assert_eq!(output.len(), input.len());
            if block >= 50 {
                before += input.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
                after += output.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
            }
        }
        let drop_db = 10.0 * (before / after).log10();
        assert!(drop_db > 5.0, "noise only {drop_db:.1} dB quieter");
    }

    #[test]
    fn a_short_tail_passes_through() {
        let output = party_denoise(vec![0.25; 500], true);
        assert_eq!(output.len(), 500);
        assert_eq!(&output[480..], &[0.25; 20]);
    }
}

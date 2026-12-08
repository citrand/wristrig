//! Fallback OS hotkey dispatch transport powered by `enigo`.

use enigo::{Direction, Enigo, Key, Keyboard, Settings};

use crate::actions::ActionError;

/// Dispatch a key combination (e.g., `["Ctrl", "Shift", "M"]`) via OS input synthesis.
pub async fn dispatch_hotkey(keys: &[String]) -> Result<String, ActionError> {
    if keys.is_empty() {
        return Err(ActionError::Transport(
            "hotkey list cannot be empty".to_string(),
        ));
    }

    let parsed: Vec<Key> = keys
        .iter()
        .map(|k| parse_key(k))
        .collect::<Result<Vec<_>, _>>()?;

    let combo_label = keys.join("+");
    tokio::task::spawn_blocking(move || -> Result<(), ActionError> {
        let mut enigo = Enigo::new(&Settings::default())
            .map_err(|e| ActionError::Transport(format!("failed to initialize hotkey input: {e}")))?;

        for key in &parsed {
            enigo
                .key(*key, Direction::Press)
                .map_err(|e| ActionError::Transport(format!("key press failed: {e}")))?;
        }
        for key in parsed.iter().rev() {
            enigo
                .key(*key, Direction::Release)
                .map_err(|e| ActionError::Transport(format!("key release failed: {e}")))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| ActionError::Transport(format!("hotkey worker panicked: {e}")))??;

    Ok(format!("Hotkey {combo_label}"))
}

fn parse_key(raw: &str) -> Result<Key, ActionError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Ok(Key::Control),
        "shift" => Ok(Key::Shift),
        "alt" | "option" => Ok(Key::Alt),
        "meta" | "win" | "super" | "cmd" => Ok(Key::Meta),
        "enter" | "return" => Ok(Key::Return),
        "tab" => Ok(Key::Tab),
        "space" => Ok(Key::Space),
        "esc" | "escape" => Ok(Key::Escape),
        "backspace" => Ok(Key::Backspace),
        "delete" | "del" => Ok(Key::Delete),
        "up" => Ok(Key::UpArrow),
        "down" => Ok(Key::DownArrow),
        "left" => Ok(Key::LeftArrow),
        "right" => Ok(Key::RightArrow),
        "f1" => Ok(Key::F1),
        "f2" => Ok(Key::F2),
        "f3" => Ok(Key::F3),
        "f4" => Ok(Key::F4),
        "f5" => Ok(Key::F5),
        "f6" => Ok(Key::F6),
        "f7" => Ok(Key::F7),
        "f8" => Ok(Key::F8),
        "f9" => Ok(Key::F9),
        "f10" => Ok(Key::F10),
        "f11" => Ok(Key::F11),
        "f12" => Ok(Key::F12),
        other => {
            let mut chars = other.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                Ok(Key::Unicode(ch))
            } else {
                Err(ActionError::Transport(format!("unsupported hotkey '{raw}'")))
            }
        }
    }
}

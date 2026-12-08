//! External process and URI (`steam://...`) launch transport.

use tokio::process::Command;

use crate::actions::ActionError;

/// Spawn an external binary with arguments, or open a URI via the OS shell handler.
#[allow(dead_code)]
pub async fn execute_launch(program: &str, args: &[String]) -> Result<String, ActionError> {
    if program.contains("://") {
        #[cfg(target_os = "windows")]
        {
            Command::new("cmd")
                .args(["/C", "start", "", program])
                .spawn()
                .map_err(|e| ActionError::Transport(format!("failed to open URI {program}: {e}")))?;
        }

        #[cfg(not(target_os = "windows"))]
        {
            Command::new("xdg-open")
                .arg(program)
                .spawn()
                .map_err(|e| ActionError::Transport(format!("failed to open URI {program}: {e}")))?;
        }

        return Ok(format!("URI opened: {program}"));
    }

    Command::new(program)
        .args(args)
        .spawn()
        .map_err(|e| ActionError::Transport(format!("failed to spawn {program}: {e}")))?;

    Ok(format!("Launched {program}"))
}

use serde::{Deserialize, Serialize};

/// Commands sent from `syncplay-mpv` to `syncplay-ime-bar` over `stdin` JSON lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum BarCommand {
    Show {
        mode: String,
        prompt: String,
        #[serde(default)]
        initial: String,
    },
    Hide,
    Quit,
}

/// Events emitted by `syncplay-ime-bar` to `syncplay-mpv` over `stdout` JSON lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BarEvent {
    Ready,
    Submit { mode: String, text: String },
    Cancel { mode: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_cjk_commands_and_events() {
        let show = r#"{"cmd":"show","mode":"chat","prompt":"Chat (#アニメ)","initial":""}"#;
        let parsed: BarCommand = serde_json::from_str(show).unwrap();
        assert_eq!(
            parsed,
            BarCommand::Show {
                mode: "chat".to_string(),
                prompt: "Chat (#アニメ)".to_string(),
                initial: String::new(),
            }
        );

        let submit = BarEvent::Submit {
            mode: "chat".to_string(),
            text: "同期再生テスト".to_string(),
        };
        let encoded = serde_json::to_string(&submit).unwrap();
        let decoded: BarEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, submit);
    }
}

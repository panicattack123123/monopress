use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Lang {
    #[default]
    Ru,
    En,
}

impl Lang {
    pub fn pick<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        match self {
            Lang::Ru => ru,
            Lang::En => en,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Lang::Ru => "RU",
            Lang::En => "EN",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Lang::Ru => Lang::En,
            Lang::En => Lang::Ru,
        }
    }

    pub fn trim_tip(self) -> &'static str {
        self.pick("Обрезать видео", "Trim video")
    }

    pub fn trim_unavailable_tip(self) -> &'static str {
        self.pick(
            "Обрезка недоступна (клип короче 0.5 с)",
            "Trim unavailable (clip shorter than 0.5s)",
        )
    }

    pub fn mute_tip(self, muted: bool) -> &'static str {
        if muted {
            self.pick("Включить звук", "Unmute audio")
        } else {
            self.pick("Без звука (отдать битрейт видео)", "Mute audio (more video bitrate)")
        }
    }

    pub fn no_audio_tip(self) -> &'static str {
        self.pick("Нет аудиодорожки", "No audio track")
    }

    pub fn global_mute_tip(self) -> &'static str {
        self.pick("Звук отключён глобально в настройках", "Muted globally in settings")
    }

    pub fn trim_start_lbl(self) -> &'static str {
        self.pick("Начало", "Start")
    }

    pub fn trim_end_lbl(self) -> &'static str {
        self.pick("Конец", "End")
    }

    pub fn trim_total_lbl(self) -> &'static str {
        self.pick("Итого", "Duration")
    }

    pub fn trim_reset_lbl(self) -> &'static str {
        self.pick("Сброс", "Reset")
    }

    pub fn stream_copy_lbl(self) -> &'static str {
        self.pick("Без перекодирования (быстро)", "Stream copy (instant)")
    }
}

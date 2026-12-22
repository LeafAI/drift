import { useState } from "react";
import { loadSound, parseSound, playSound, saveSound, SOUNDS, unlockSound } from "../lib/sound";
import { t } from "../strings";

/** Saved as soon as it is picked, and played once so the user hears the choice. */
export function NotificationSoundSetting() {
  const [sound, setSound] = useState(loadSound);
  const preview = (id = sound) => {
    unlockSound();
    // Give a new audio context a moment to start before playing into it.
    setTimeout(() => playSound(id, t.notifyPermission), 50);
  };
  return (
    <div className="workspace-setting-row">
      <span>{t.notifySound}</span>
      <span>
        <select
          name="settings-panel-notification-sound"
          aria-label={t.notifySound}
          value={sound}
          onChange={(e) => {
            const next = parseSound(e.target.value);
            setSound(next);
            saveSound(next);
            preview(next);
          }}
        >
          {SOUNDS.map((s) => (
            <option key={s.id} value={s.id}>{s.label}</option>
          ))}
        </select>{" "}
        <button type="button" className="workspace-soft-action" disabled={sound === "off"} onClick={() => preview()}>
          {t.notifyPlay}
        </button>
      </span>
    </div>
  );
}

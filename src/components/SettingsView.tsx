import { useEffect, useState } from "react";

import type { Backend } from "../api/client";
import { toApiError } from "../api/client";
import type { LlmStatus, OcrLanguageInfo, RerankStatus } from "../api/types";
import { LANGUAGES, language, markOcrChosen, t, type Language } from "../i18n";

interface Props {
  backend: Backend;
  onLanguage: (language: Language) => void;
  onError: (message: string) => void;
  onAiChanged?: () => void;
  /** Files done in the running scan: re-reads move `pendingRereads`. */
  indexDone: number;
  busy: boolean;
}

const OCR_ORDER = ["tur", "eng", "tur+eng"];

/** App language and the document language scanned pages are read in. */
export function SettingsView({ backend, onLanguage, onError, onAiChanged, indexDone, busy }: Props) {
  const [ocr, setOcr] = useState<OcrLanguageInfo | null>(null);
  const [saving, setSaving] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const [updateDir, setUpdateDir] = useState("");
  const [updateStatus, setUpdateStatus] = useState<string | null>(null);
  const [synonyms, setSynonyms] = useState("");
  const [synonymsStatus, setSynonymsStatus] = useState<string | null>(null);
  const [officeOcr, setOfficeOcr] = useState(true);
  const [officeOcrStatus, setOfficeOcrStatus] = useState<string | null>(null);
  const [rerankDir, setRerankDir] = useState("");
  const [rerankEnabled, setRerankEnabled] = useState(false);
  const [rerankInfo, setRerankInfo] = useState<RerankStatus | null>(null);
  const [llmServer, setLlmServer] = useState("");
  const [llmModel, setLlmModel] = useState("");
  const [llmInfo, setLlmInfo] = useState<LlmStatus | null>(null);

  useEffect(() => {
    let alive = true;
    backend.intranetUpdateDir().then((dir) => alive && setUpdateDir(dir ?? ""), () => {});
    backend.customSynonyms().then((text) => alive && setSynonyms(text), () => {});
    backend.officeImageOcr().then((enabled) => alive && setOfficeOcr(enabled), () => {});
    backend.rerankStatus().then(
      (st) => {
        if (!alive) return;
        setRerankInfo(st);
        setRerankDir(st.modelDir ?? "");
        setRerankEnabled(st.enabled);
      },
      () => {},
    );
    backend.llmStatus().then(
      (st) => {
        if (!alive) return;
        setLlmInfo(st);
        setLlmServer(st.serverPath ?? "");
        setLlmModel(st.modelPath ?? "");
      },
      () => {},
    );
    return () => {
      alive = false;
    };
  }, [backend]);

  useEffect(() => {
    let alive = true;
    backend.ocrLanguage().then(
      (info) => alive && setOcr(info),
      (error: unknown) => alive && onError(t.errors[toApiError(error).code]),
    );
    return () => {
      alive = false;
    };
  }, [backend, onError, indexDone, busy]);

  const pickOcr = async (next: string) => {
    if (!ocr || next === ocr.language || saving) return;
    setSaving(next);
    setSaved(false);
    try {
      setOcr(await backend.setOcrLanguage(next));
      markOcrChosen();
      setSaved(true);
    } catch (error) {
      onError(t.errors[toApiError(error).code]);
    } finally {
      setSaving(null);
    }
  };

  return (
    <div className="page-view settings">
      <header className="page-header">
        <div>
          <h1>{t.settings.title}</h1>
          <p>{t.settings.lead}</p>
        </div>
      </header>

      <section className="panel settings-section">
        <fieldset>
          <legend>{t.settings.language}</legend>
          <p className="settings-help">{t.settings.languageHelp}</p>
          <div className="segmented" role="group" aria-label={t.settings.language}>
            {LANGUAGES.map((lang) => (
              <button
                key={lang}
                lang={lang}
                aria-pressed={language === lang}
                onClick={() => language !== lang && onLanguage(lang)}
              >
                {t.settings.languages[lang]}
              </button>
            ))}
          </div>
        </fieldset>
      </section>

      <section className="panel settings-section">
        <fieldset disabled={!ocr || saving !== null}>
          <legend>{t.settings.ocr}</legend>
          <p className="settings-help">{t.settings.ocrHelp}</p>
          {!ocr && <p className="muted">{t.settings.loading}</p>}
          {ocr && (
            <div className="option-list">
              {OCR_ORDER.map((code) => {
                const option = t.settings.ocrOptions[code];
                const installed = ocr.available.includes(code);
                if (!option) return null;
                return (
                  <label key={code} className={`option${installed ? "" : " unavailable"}`}>
                    <input
                      type="radio"
                      name="ocr-language"
                      value={code}
                      checked={ocr.language === code}
                      disabled={!installed}
                      onChange={() => void pickOcr(code)}
                    />
                    <span className="option-text">
                      <span className="option-title">{option.title}</span>
                      <span className="option-help">{installed ? option.help : t.settings.ocrMissing}</span>
                    </span>
                  </label>
                );
              })}
            </div>
          )}
          <p className="settings-status" role="status">
            {ocr && ocr.pendingRereads > 0 ? t.settings.rereading(ocr.pendingRereads) : saved ? t.settings.saved : ""}
          </p>
        </fieldset>
      </section>

      <section className="panel settings-section">
        <fieldset>
          <legend>{t.intranetUpdate.title}</legend>
          <p className="settings-help">{t.intranetUpdate.help}</p>
          <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
            <input
              type="text"
              value={updateDir}
              onChange={(e) => setUpdateDir(e.target.value)}
              placeholder={t.intranetUpdate.placeholder}
              style={{ flex: "1 1 280px", height: 32, padding: "0 10px", border: "1px solid var(--border-strong)", borderRadius: "var(--radius)", background: "var(--surface)", color: "var(--text)" }}
            />
            <button
              type="button"
              className="btn small"
              onClick={() =>
                void backend
                  .pickSingleFolder()
                  .then((picked) => picked && setUpdateDir(picked))
                  .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
              }
            >
              {t.intranetUpdate.pick}
            </button>
            <button
              type="button"
              className="btn small primary"
              onClick={() => {
                setUpdateStatus(null);
                void backend
                  .setIntranetUpdateDir(updateDir.trim() || null)
                  .then((savedDir) => {
                    setUpdateDir(savedDir ?? "");
                    setUpdateStatus(t.settings.saved);
                  })
                  .catch((e: unknown) => onError(t.errors[toApiError(e).code]));
              }}
            >
              {t.intranetUpdate.save}
            </button>
            {updateDir && (
              <button
                type="button"
                className="btn small"
                onClick={() => {
                  setUpdateStatus(null);
                  void backend
                    .checkUpdate()
                    .then((info) =>
                      setUpdateStatus(info.available && info.version ? t.intranetUpdate.found(info.version) : t.intranetUpdate.none),
                    )
                    .catch((e: unknown) => onError(t.errors[toApiError(e).code]));
                }}
              >
                {t.intranetUpdate.checkNow}
              </button>
            )}
          </div>
          {updateStatus && <p className="settings-status" role="status">{updateStatus}</p>}
        </fieldset>
      </section>

      <section className="panel settings-section">
        <fieldset>
          <legend>{t.settings.synonymsTitle}</legend>
          <p className="settings-help">{t.settings.synonymsHelp}</p>
          <textarea
            rows={4}
            value={synonyms}
            onChange={(e) => setSynonyms(e.target.value)}
            placeholder={t.settings.synonymsPlaceholder}
            style={{ width: "100%", padding: 8, border: "1px solid var(--border-strong)", borderRadius: "var(--radius)", background: "var(--surface)", color: "var(--text)", fontFamily: "inherit", fontSize: 13 }}
          />
          <div style={{ display: "flex", alignItems: "center", gap: 10, marginTop: 8 }}>
            <button
              type="button"
              className="btn small primary"
              onClick={() => {
                setSynonymsStatus(null);
                void backend
                  .setCustomSynonyms(synonyms)
                  .then((savedText) => {
                    setSynonyms(savedText);
                    setSynonymsStatus(t.settings.saved);
                  })
                  .catch((e: unknown) => onError(t.errors[toApiError(e).code]));
              }}
            >
              {t.settings.synonymsSave}
            </button>
            {synonymsStatus && <span className="settings-status" role="status">{synonymsStatus}</span>}
          </div>
        </fieldset>
      </section>

      <section className="panel settings-section">
        <fieldset>
          <legend>{t.settings.officeOcrTitle}</legend>
          <p className="settings-help">{t.settings.officeOcrHelp}</p>
          <label style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13, cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={officeOcr}
              onChange={(e) => {
                const next = e.target.checked;
                setOfficeOcr(next);
                setOfficeOcrStatus(null);
                void backend
                  .setOfficeImageOcr(next)
                  .then((savedVal) => {
                    setOfficeOcr(savedVal);
                    setOfficeOcrStatus(t.settings.saved);
                  })
                  .catch((err: unknown) => onError(t.errors[toApiError(err).code]));
              }}
            />
            <span>{t.settings.officeOcrLabel}</span>
          </label>
          {officeOcrStatus && <p className="settings-status" role="status">{officeOcrStatus}</p>}
        </fieldset>
      </section>

      <section className="panel settings-section">
        <fieldset>
          <legend>{t.ai.title}</legend>
          <p className="settings-help">{t.ai.help}</p>

          <div style={{ marginTop: 12 }}>
            <strong style={{ fontSize: 13 }}>{t.ai.rerankerTitle}</strong>
            <p className="settings-help" style={{ paddingTop: 2 }}>{t.ai.rerankerHelp}</p>
            <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
              <input
                type="text"
                value={rerankDir}
                onChange={(e) => setRerankDir(e.target.value)}
                placeholder={t.ai.rerankerPlaceholder}
                className="ai-input"
              />
              <button
                type="button"
                className="btn small"
                onClick={() =>
                  void backend
                    .pickSingleFolder()
                    .then((picked) => picked && setRerankDir(picked))
                    .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                }
              >
                {t.ai.pickFolder}
              </button>
              <button
                type="button"
                className="btn small primary"
                onClick={() =>
                  void backend
                    .setReranker(rerankDir.trim() || null, rerankEnabled)
                    .then((st) => {
                      setRerankInfo(st);
                      setRerankDir(st.modelDir ?? "");
                      setRerankEnabled(st.enabled);
                      onAiChanged?.();
                    })
                    .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                }
              >
                {t.ai.save}
              </button>
            </div>
            <label style={{ display: "inline-flex", alignItems: "center", gap: 8, marginTop: 8, fontSize: 13, cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={rerankEnabled}
                onChange={(e) => {
                  const next = e.target.checked;
                  setRerankEnabled(next);
                  void backend
                    .setReranker(rerankDir.trim() || null, next)
                    .then((st) => {
                      setRerankInfo(st);
                      onAiChanged?.();
                    })
                    .catch((err: unknown) => onError(t.errors[toApiError(err).code]));
                }}
              />
              <span>{t.ai.rerankerEnable}</span>
            </label>
            {rerankInfo && (
              <p className="settings-status" role="status">
                {rerankInfo.ready ? t.ai.statusReady : t.ai.statusOff} · {rerankInfo.detail}
              </p>
            )}
          </div>

          <div style={{ marginTop: 18, paddingTop: 14, borderTop: "1px solid var(--border)" }}>
            <strong style={{ fontSize: 13 }}>{t.ai.llmTitle}</strong>
            <p className="settings-help" style={{ paddingTop: 2 }}>{t.ai.llmHelp}</p>
            <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
              <label style={{ fontSize: 12.5 }}>
                <span className="muted" style={{ display: "block", marginBottom: 4 }}>{t.ai.serverLabel}</span>
                <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
                  <input
                    type="text"
                    value={llmServer}
                    onChange={(e) => setLlmServer(e.target.value)}
                    placeholder={t.ai.serverPlaceholder}
                    className="ai-input"
                  />
                  <button
                    type="button"
                    className="btn small"
                    onClick={() =>
                      void backend
                        .pickFile("llama-server", ["exe"])
                        .then((picked) => picked && setLlmServer(picked))
                        .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                    }
                  >
                    {t.ai.pickFile}
                  </button>
                </div>
              </label>
              <label style={{ fontSize: 12.5 }}>
                <span className="muted" style={{ display: "block", marginBottom: 4 }}>{t.ai.modelLabel}</span>
                <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
                  <input
                    type="text"
                    value={llmModel}
                    onChange={(e) => setLlmModel(e.target.value)}
                    placeholder={t.ai.modelPlaceholder}
                    className="ai-input"
                  />
                  <button
                    type="button"
                    className="btn small"
                    onClick={() =>
                      void backend
                        .pickFile("GGUF Model", ["gguf"])
                        .then((picked) => picked && setLlmModel(picked))
                        .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                    }
                  >
                    {t.ai.pickFile}
                  </button>
                </div>
              </label>
              <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
                <button
                  type="button"
                  className="btn small primary"
                  onClick={() =>
                    void backend
                      .setLlmConfig({
                        serverPath: llmServer.trim() || null,
                        modelPath: llmModel.trim() || null,
                      })
                      .then((st) => {
                        setLlmInfo(st);
                        setLlmServer(st.serverPath ?? "");
                        setLlmModel(st.modelPath ?? "");
                        onAiChanged?.();
                      })
                      .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                  }
                >
                  {t.ai.save}
                </button>
                {(llmServer || llmModel) && (
                  <button
                    type="button"
                    className="btn small"
                    onClick={() =>
                      void backend
                        .setLlmConfig({ serverPath: null, modelPath: null })
                        .then((st) => {
                          setLlmInfo(st);
                          setLlmServer("");
                          setLlmModel("");
                          onAiChanged?.();
                        })
                        .catch((e: unknown) => onError(t.errors[toApiError(e).code]))
                    }
                  >
                    {t.ai.clear}
                  </button>
                )}
              </div>
              {llmInfo && (
                <p className="settings-status" role="status">
                  {llmInfo.ready ? t.ai.statusReady : t.ai.statusOff} · {llmInfo.detail}
                </p>
              )}
            </div>
          </div>
        </fieldset>
      </section>
    </div>
  );
}

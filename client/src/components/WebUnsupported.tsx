// 网页版：需要安全环境（HTTPS 或 localhost）以及 WebCodecs 视频解码。
// airhand-web 在同一个端口上同时支持 HTTP 和 HTTPS，所以只要把地址换成 https:// 就行。
import { api } from "../lib/api";
import { useT } from "../lib/i18n";
import { IconWarn } from "./Icons";
import { LangSwitch } from "./SettingsView";

export type Unsupported = "insecure" | "noWebCodecs";

export function webUnsupported(): Unsupported | null {
  if (api.kind !== "web") return null;
  if (!window.isSecureContext) return "insecure";
  if (typeof VideoDecoder === "undefined") return "noWebCodecs";
  return null;
}

export function WebUnsupported({ reason }: { reason: Unsupported }) {
  const t = useT();
  const https = new URL(location.href);
  https.protocol = "https:";
  return (
    <div className="app">
      <main className="main">
        <div className="home">
          <div className="home-inner">
            <section className="card notice-card">
              <div className="notice-icon">
                <IconWarn size={22} />
              </div>
              {reason === "insecure" ? (
                <>
                  <h1 className="card-title">{t("web.insecure.title")}</h1>
                  <p className="card-text">{t("web.insecure.body")}</p>
                  <a className="primary-btn large link-btn" href={https.href}>
                    {https.href}
                  </a>
                  <p className="field-hint">{t("web.insecure.cert")}</p>
                </>
              ) : (
                <>
                  <h1 className="card-title">{t("web.unsupported.title")}</h1>
                  <p className="card-text">{t("web.unsupported.body")}</p>
                </>
              )}
              <LangSwitch />
            </section>
          </div>
        </div>
      </main>
    </div>
  );
}

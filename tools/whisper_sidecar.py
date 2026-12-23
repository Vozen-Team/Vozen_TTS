#!/usr/bin/env python3
"""Sidecar de STT persistente para o Vozen (Fase 4).

Carrega o modelo faster-whisper UMA vez e transcreve N pedidos — como o sidecar
kokoro (evita pagar o cold-load por utterance). Protocolo simples de linhas:

  entrada (stdin):  1 LINHA = caminho de um ficheiro WAV a transcrever, ou JSON
                    {"path": "...", "lang": "pt", "beam": 1} (lang e beam opcionais)
  saida (stdout):   1 LINHA JSON por pedido -> {"text": "...", "lang": "en"}  ou  {"error": "..."}
  arranque:         emite {"ready": true, "model": "..."} depois de carregar o modelo

faster-whisper reamostra o audio internamente (via av/ffmpeg), por isso aceita WAV a
qualquer taxa (o recorder do bot da 48kHz). vad_filter corta silencio (melhor precisao +
menos tokens). beam_size=1 (greedy) para latencia baixa (STT ao vivo). Ver docs/SPIKE-STT.md.

--lang FORCA a lingua (ex. 'pt'): a auto-detecao do Whisper em fala real e curta de
Discord falha muito (transcreve PT como checo/sueco). O bot passa o locale do servidor.
Se a lingua for invalida/nao suportada, cai na auto-detecao (fallback seguro).
"""
import sys
import json
import argparse
import os

# PRIVACY RULE: this sidecar only turns speech into text. The bot already knows who is
# speaking from Discord's per-member audio streams. Never add speaker identification,
# diarization (e.g. pyannote) or voiceprints/voice embeddings here: that is biometric
# processing (GDPR art. 9, Illinois BIPA) and is excluded by policy. See
# docs/PRIVACY-OPERATIONS.md.

# Limiares ANTI-ALUCINACAO (ver o filtro no loop). O Whisper inventa frases sobre
# silencio/ruido; estes cortes usam a confianca do proprio modelo para as descartar.
#  - no_speech_prob > 0.6  => o segmento e provavelmente NAO-fala (silencio/ruido).
#  - avg_logprob   < -1.0  => transcricao de baixa confianca (tipicamente alucinada).
NO_SPEECH_MAX = 0.6
AVG_LOGPROB_MIN = -1.0


def parse_request(line: str, default_beam: int) -> tuple[str, str, int]:
    """Devolve (caminho, lingua, beam) de uma linha de entrada; caminho vazio = ignorar."""
    request = line.strip()
    if not request.startswith("{"):
        return request, "", default_beam
    try:
        payload = json.loads(request)
        path = str(payload.get("path", "")).strip()
        lang = str(payload.get("lang", "")).strip().lower()
        beam = max(1, int(payload.get("beam", default_beam)))
    except (TypeError, ValueError):
        return "", "", default_beam
    return path, lang, beam


def main() -> None:
    ap = argparse.ArgumentParser()
    # O Rust passa WHISPER_MODEL pelo ambiente. Mantemos ``base`` como fallback
    # para instalações antigas, mas não ignoramos a configuração do runtime.
    ap.add_argument("--model", default=os.environ.get("WHISPER_MODEL", "base"))
    ap.add_argument("--compute", default="int8")
    ap.add_argument("--threads", type=int, default=2)
    ap.add_argument("--lang", default="")  # lingua FORCADA; "" => auto-detecao
    args = ap.parse_args()

    try:
        beam_size = max(1, int(os.environ.get("WHISPER_BEAM_SIZE", "5")))
    except ValueError:
        beam_size = 5

    from faster_whisper import WhisperModel

    model = WhisperModel(
        args.model, device="cpu", compute_type=args.compute, cpu_threads=args.threads
    )
    forced = (
        args.lang.strip().lower()
        or os.environ.get("WHISPER_LANGUAGE", "").strip().lower()
        or None
    )
    print(json.dumps({"ready": True, "model": args.model, "lang": forced or "auto"}), flush=True)

    for line in sys.stdin:
        path, request_lang, request_beam = parse_request(line, beam_size)
        if not path:
            continue
        try:
            forced_for_request = request_lang or forced
            kwargs = dict(
                # Mensagens gravadas podem pagar alguns ms extra por uma
                # transcrição substancialmente mais estável que greedy (1); as longas e
                # a fala ao vivo pedem beam 1 para acabarem dentro do tempo que o bot espera.
                beam_size=request_beam,
                temperature=0.0,
                vad_filter=True,
                # Sem isto, o Whisper repete/arrasta texto de segmentos anteriores (loops).
                condition_on_previous_text=False,
            )
            try:
                segments, info = model.transcribe(path, language=forced_for_request, **kwargs)
            except ValueError:
                # Lingua forcada nao suportada pelo modelo -> cai na auto-detecao.
                segments, info = model.transcribe(path, **kwargs)
            # ANTI-ALUCINACAO: o Whisper INVENTA frases sobre silencio/ruido. Filtra por
            # confianca do proprio modelo — descarta segmentos provavelmente-nao-fala
            # (no_speech_prob alto) ou de baixa confianca (avg_logprob baixo). Isto e o que
            # mata o "manda texto aleatorio quando ninguem fala".
            kept = []
            for s in segments:
                if getattr(s, "no_speech_prob", 0.0) > NO_SPEECH_MAX:
                    continue
                if getattr(s, "avg_logprob", 0.0) < AVG_LOGPROB_MIN:
                    continue
                txt = s.text.strip()
                if txt:
                    kept.append(txt)
            print(json.dumps({"text": " ".join(kept).strip(), "lang": info.language}), flush=True)
        except Exception as e:  # noqa: BLE001 — devolve o erro ao chamador, nunca crasha o sidecar
            print(json.dumps({"error": str(e)[:200]}), flush=True)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Sidecar de STT persistente para o Vozen (Fase 4).

Carrega o modelo faster-whisper UMA vez e transcreve N pedidos — como o sidecar
kokoro (evita pagar o cold-load por utterance). Protocolo simples de linhas:

  entrada (stdin):  1 LINHA = caminho de um ficheiro WAV a transcrever, ou JSON
                    {"path": "...", "lang": "pt", "usual": "pt", "beam": 1}, so com o
                    path obrigatorio; usual e a lingua que essa pessoa falava antes
  saida (stdout):   1 LINHA JSON por pedido -> {"text": "...", "lang": "en", "sure": true}  ou
                    {"error": "..."}; sure diz se a lingua foi adivinhada com certeza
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
from typing import NamedTuple

# PRIVACY RULE: this sidecar only turns speech into text. The bot already knows who is
# speaking from Discord's per-member audio streams. Never add speaker identification,
# diarization (e.g. pyannote) or voiceprints/voice embeddings here: that is biometric
# processing (GDPR art. 9, Illinois BIPA) and is excluded by policy. See
# docs/PRIVACY-OPERATIONS.md.

# Limiares ANTI-ALUCINACAO (ver o filtro no loop). O Whisper inventa frases sobre
# silencio/ruido; estes cortes usam a confianca do proprio modelo para as descartar.
#  - no_speech_prob > 0.6  => o segmento e provavelmente NAO-fala (silencio/ruido).
#  - avg_logprob   < -1.0  => transcricao de baixa confianca (tipicamente alucinada).
#  - compression_ratio > 2.4 => a mesma frase repetida em ciclo.
NO_SPEECH_MAX = 0.6
AVG_LOGPROB_MIN = -1.0
COMPRESSION_RATIO_MAX = 2.4

# O faster-whisper enche cada pedido ate 30 s antes de o analisar, e a analise e quase todo o
# tempo de uma frase curta. Analisamos so o som que existe e esta margem, com um minimo de 10 s,
# porque numa palavra sozinha o modelo troca mais de lingua (em janelas de 10 ms).
ENCODE_MARGIN_FRAMES = 300
ENCODE_MIN_FRAMES = 1000
# Com mais fala do que isto, em segundos, so o fim foi encurtado: nao se repete.
RETRY_MAX_SPEECH = 30.0
# O modelo foi treinado com 30 s: com menos, as vezes perde a frase ou troca de lingua. Uma
# resposta com menos confianca do que isto repete-se com a analise completa.
SURE_LANGUAGE = 0.8
SURE_AVG_LOGPROB = -0.7


class ShortEncoding:
    """Faz `model.encode` analisar so o som que existe, uma vez por pedido.

    Sem lingua escolhida, o faster-whisper analisa duas vezes o mesmo som: para adivinhar a
    lingua e para o transcrever. A segunda vez recebe aqui a resposta da primeira.
    """

    def __init__(self, model) -> None:
        self.start()
        self._encode = getattr(model, "encode", None)
        if self._encode is not None:
            model.encode = self.encode

    def start(self) -> None:
        """Um pedido novo: nada do anterior conta."""
        self.full = False
        self.was_cut = False
        self._last = None

    def encode(self, features):
        if getattr(features, "ndim", 0) != 2:
            return self._encode(features)
        used = features.any(axis=0).nonzero()[0]
        end = int(used[-1]) + 1 if len(used) else 0
        if self._is_the_last_sound(features, end):
            return self._last[-1]
        self._last = None
        size = features.shape[1]
        if not self.full:
            size = max(end + ENCODE_MARGIN_FRAMES, ENCODE_MIN_FRAMES)
            size += size % 2  # o modelo junta as janelas duas a duas
            self.was_cut = self.was_cut or size < features.shape[1]
        output = self._encode(features[:, :size])
        self._last = (self.full, features.copy(), end, output)
        return output

    def _is_the_last_sound(self, features, end: int) -> bool:
        if self._last is None:
            return False
        full, last_features, last_end, _output = self._last
        # Para transcrever, o faster-whisper deixa de fora a ultima janela que usou para a lingua.
        shared = max(last_end - 1, 0)
        return (
            full == self.full
            and features.shape == last_features.shape
            and shared <= end <= last_end
            and bool((features[:, :shared] == last_features[:, :shared]).all())
        )


class Heard(NamedTuple):
    """Uma resposta do modelo."""

    kept: list[str]  # as frases que se aproveitam
    confidence: float  # a da frase menos certa das que se aproveitam
    doubtful: bool  # nada se aproveita, ou ha uma frase pouco certa, mesmo das que ficaram de fora
    info: object


def heard(segments, info) -> Heard:
    kept, confidence, doubtful = [], 0.0, False
    for s in segments:
        logprob = getattr(s, "avg_logprob", 0.0)
        repeated = getattr(s, "compression_ratio", 0.0) > COMPRESSION_RATIO_MAX
        doubtful = doubtful or repeated or logprob < SURE_AVG_LOGPROB
        # ANTI-ALUCINACAO: o Whisper INVENTA frases sobre silencio/ruido. Filtra por
        # confianca do proprio modelo — descarta segmentos provavelmente-nao-fala
        # (no_speech_prob alto) ou de baixa confianca (avg_logprob baixo). Isto e o que
        # mata o "manda texto aleatorio quando ninguem fala".
        if getattr(s, "no_speech_prob", 0.0) > NO_SPEECH_MAX or logprob < AVG_LOGPROB_MIN or repeated:
            continue
        txt = s.text.strip()
        if txt:
            kept.append(txt)
            confidence = min(confidence, logprob)
    return Heard(kept, confidence if kept else float("-inf"), doubtful or not kept, info)


def knows_the_language(info) -> bool:
    return getattr(info, "language_probability", 1.0) >= SURE_LANGUAGE


def answer(model, encoding: ShortEncoding, path: str, told, usual, options: dict) -> dict:
    """Transcreve um pedido. `told` e a lingua escolhida; `usual`, a que a pessoa falava antes."""

    def attempt(language) -> Heard:
        try:
            segments, info = model.transcribe(path, language=language, **options)
        except ValueError:
            # Lingua nao suportada pelo modelo -> cai na auto-detecao.
            segments, info = model.transcribe(path, **options)
        return heard(segments, info)

    encoding.start()
    language = told
    best = attempt(language)
    certain = bool(told) or knows_the_language(best.info)
    guessed = not told and certain and not best.doubtful
    speech = getattr(best.info, "duration_after_vad", 1.0)
    # Sem fala nenhuma depois do vad_filter, nao ha nada para repetir.
    if speech > 0:
        if not certain and usual:
            # "Sim" ou "ok" nao chegam para adivinhar a lingua: vale a das frases anteriores, a
            # nao ser que as palavras facam mais sentido na lingua adivinhada.
            certain = True
            if usual == best.info.language:
                language = usual
            else:
                other = attempt(usual)
                if other.confidence >= best.confidence:
                    language, best = usual, other
        repeat = best.doubtful or not certain
        if repeat and encoding.was_cut and speech <= RETRY_MAX_SPEECH:
            encoding.full = True
            best = attempt(language)
            guessed = not language and knows_the_language(best.info) and not best.doubtful
    return {"text": " ".join(best.kept).strip(), "lang": best.info.language, "sure": guessed}


def parse_request(line: str, default_beam: int) -> tuple[str, str, str, int]:
    """Devolve (caminho, lingua, lingua habitual, beam) de uma linha de entrada; caminho vazio = ignorar."""
    request = line.strip()
    if not request.startswith("{"):
        return request, "", "", default_beam
    try:
        payload = json.loads(request)
        path = str(payload.get("path", "")).strip()
        lang = str(payload.get("lang", "")).strip().lower()
        usual = str(payload.get("usual", "")).strip().lower()
        beam = max(1, int(payload.get("beam", default_beam)))
    except (TypeError, ValueError):
        return "", "", "", default_beam
    return path, lang, usual, beam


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
    encoding = ShortEncoding(model)
    forced = (
        args.lang.strip().lower()
        or os.environ.get("WHISPER_LANGUAGE", "").strip().lower()
        or None
    )
    print(json.dumps({"ready": True, "model": args.model, "lang": forced or "auto"}), flush=True)

    for line in sys.stdin:
        path, told, usual, beam = parse_request(line, beam_size)
        if not path:
            continue
        try:
            options = dict(
                # Mensagens gravadas podem pagar alguns ms extra por uma
                # transcrição substancialmente mais estável que greedy (1); as longas e
                # a fala ao vivo pedem beam 1 para acabarem dentro do tempo que o bot espera.
                beam_size=beam,
                temperature=0.0,
                vad_filter=True,
                # Sem isto, o Whisper repete/arrasta texto de segmentos anteriores (loops).
                condition_on_previous_text=False,
            )
            response = answer(model, encoding, path, told or forced, usual, options)
            print(json.dumps(response), flush=True)
        except Exception as e:  # noqa: BLE001 — devolve o erro ao chamador, nunca crasha o sidecar
            print(json.dumps({"error": str(e)[:200]}), flush=True)


if __name__ == "__main__":
    main()

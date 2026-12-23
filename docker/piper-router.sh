#!/bin/sh
set -eu
# Vozen passes --model as its first argument. Only the expansion models and the
# voice from Portugal require the new phonemizer; leave all other voices on the legacy CLI.
if [ "${1:-}" = "--model" ]; then
    case "${2##*/}" in
        af_ZA-piper_google-medium.onnx|bg_BG-dimitar-medium.onnx|bn_BD-piper_google-medium.onnx|et_EE-news-medium.onnx|\
        eu_ES-antton-medium.onnx|gu_IN-piper_google-medium.onnx|kn_IN-piper_google-medium.onnx|lt_LT-reginute1-medium.onnx|\
        ml_IN-piper_google-medium.onnx|mr_IN-piper_google-medium.onnx|no_NO-talesyntese-medium.onnx|pt_PT-tugao-medium.onnx|si_LK-piper_google-medium.onnx|\
        sq_AL-edon-medium.onnx|ta_IN-piper_google-medium.onnx|te_IN-venkatesh-medium.onnx|ur_PK-aegis_female-medium.onnx)
            exec /app/tools/piper-venv/bin/piper "$@"
            ;;
    esac
fi
exec /usr/local/lib/piper/piper-legacy "$@"

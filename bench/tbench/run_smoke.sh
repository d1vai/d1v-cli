#!/usr/bin/env bash
# Runs a Terminal-Bench 2.0 smoke set through several agents with the same models.
#
#   D1V_TB_KEY=... D1V_TB_BIN=<folder with Linux d1vd + d1v-run> \
#     bench/tbench/run_smoke.sh <dataset dir> <out dir> [agents] [models]
#
# <dataset dir> is the folder `harbor download terminal-bench@2.0` made (it holds one
# folder per task). Agents default to "d1vd claude codex opencode", models to the two
# free PAI models. Jobs run one after another, each with 4 trials in parallel, and every
# job writes its own folder under <out dir>, so an interrupted run can be repeated.
set -u

DATASET=${1:?dataset dir}
OUT=${2:?output dir}
AGENTS=${3:-"d1vd claude codex opencode"}
MODELS=${4:-"qwen/qwen4-35b-a3b nvidia/nemotron-3.5-super-vl-120b-a12b"}
TASKS="fix-git prove-plus-comm cobol-modernization regex-log openssl-selfsigned-cert \
nginx-request-logging constraints-scheduling log-summary-date-ranges git-leak-recovery \
sanitize-git-repo"
URL=${D1V_TB_URL:-https://pai.d1v.ai/v1}
HERE=$(cd "$(dirname "$0")" && pwd)
export PYTHONPATH="$HERE${PYTHONPATH:+:$PYTHONPATH}" D1V_TB_URL=$URL
HARBOR=${HARBOR:-harbor}

include=()
for task in $TASKS; do include+=(-i "$task"); done

for model in $MODELS; do
  for agent in $AGENTS; do
    job="${agent}__$(echo "$model" | tr '/.' '__')"
    [ -f "$OUT/$job/result.json" ] && grep -q '"finished_at": "' "$OUT/$job/result.json" \
      && { echo "skip $job (finished)"; continue; }
    echo "=== $job $(date +%H:%M:%S)"
    case $agent in
      d1vd)     flags=(--agent d1vd_agent:D1vd) ;;
      claude)   flags=(-a claude-code --base-url "${URL%/v1}" --api-key-name D1V_TB_KEY
                       --api-format anthropic_messages) ;;
      codex)    flags=(-a codex --base-url "$URL" --api-key-name D1V_TB_KEY
                       --api-format openai_responses) ;;
      opencode) flags=(-a opencode --base-url "$URL" --api-key-name D1V_TB_KEY
                       --api-format openai_chat_completions) ;;
      pi)       flags=(-a pi --base-url "$URL" --api-key-name D1V_TB_KEY
                       --api-format openai_chat_completions) ;;
      *) echo "unknown agent $agent"; continue ;;
    esac
    "$HARBOR" run -p "$DATASET" "${include[@]}" "${flags[@]}" -m "$model" \
      -o "$OUT" --job-name "$job" -n 4 -y -q > "$OUT/$job.log" 2>&1 \
      || echo "job $job exited with an error, see $OUT/$job.log"
  done
done

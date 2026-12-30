# run.sh NAME [effort] — one read-only Astra review of the snapshot
S=${REVIEW_DIR:?folder with snap/ and rev/}; n=$1
codex exec -m gpt-6.3-astra -c model_reasoning_effort="\"${2:-high}\"" -s read-only --ignore-user-config --ephemeral --json \
  --output-schema $S/rev/schema.json -o $S/rev/$n.json -C $S/snap - < $S/rev/$n.md > $S/rev/$n.log 2>&1
echo "$n exit=$? $(jq -r '"findings=\(.findings|length) " + ([.findings[].severity]|group_by(.)|map("\(.[0]):\(length)")|join(" "))' $S/rev/$n.json 2>/dev/null)"

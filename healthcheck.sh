if [ -n "${WEBHOOK_HEALTH_PORT:-}" ]; then
    port=$WEBHOOK_HEALTH_PORT
    host=${WEBHOOK_HEALTH_HOST:-${WEBHOOK_HOST:-all}}
else
    port=${WEBHOOK_PORT:-8888}
    host=${WEBHOOK_HOST:-all}
fi

case "$host" in
    loopback|all|0.0.0.0) host=127.0.0.1 ;;
    ::) host='[::1]' ;;
    *:*) host="[$host]" ;;
esac

exec wget --no-proxy --no-verbose --tries=1 --spider -- "http://$host:$port/healthz"

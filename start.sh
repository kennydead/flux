#!/bin/bash
# Claude Agent Farm — start script
set -e

mkdir -p logs
touch .env
touch config.yml

# The farm's images are private: log docker in to ghcr.io with the read-only login the license server
# hands a valid license (owner 2026-11-06). Key from LICENSE_KEY or logs/license_key.txt (Flux saves it
# there). No key / no login → the pulls below stay anonymous. The token is never printed.
LICENSE_ENDPOINT="https://oywppqdqfcypawrthfox.supabase.co/functions/v1/validate-license"
KEY="${LICENSE_KEY:-$(cat logs/license_key.txt 2>/dev/null || true)}"
KEY="$(printf %s "$KEY" | tr -d '[:space:]')"
if [ -n "$KEY" ] && { ! command -v curl >/dev/null 2>&1 || ! command -v python3 >/dev/null 2>&1; }; then
    echo "curl and python3 are needed to check the license key — pulling without a login."
elif [ -n "$KEY" ]; then
    # The body is built by python (a key with quotes stays valid JSON) and sent on stdin (not in curl's argv).
    # The answer becomes "valid [user token]" or nothing.
    # registry: 2 = this licence's own login for our registry (a mirror of ghcr.io, 2026-11-23): "valid user token host".
    ANSWER="$(KEY="$KEY" python3 -c 'import json,os; print(json.dumps({"key": os.environ["KEY"], "registry": 2}))' \
        | curl -fsS -m 10 -X POST -H 'Content-Type: application/json' --data @- "$LICENSE_ENDPOINT" 2>/dev/null \
        | python3 -c 'import json,sys
d=json.load(sys.stdin); r=d.get("registry") or {}
if d.get("valid") is True:
    print("valid " + r["username"] + " " + r["token"] + " " + ("registry.flux-ai.si" if r.get("v") == 2 and r.get("mirror_of") == "ghcr.io" and r.get("host") == "registry.flux-ai.si" else "ghcr.io")
          if r.get("username") and r.get("token") else "valid")' 2>/dev/null || true)"
    if [ -n "$ANSWER" ] && [ -n "${LICENSE_KEY:-}" ]; then
        # The farm itself reads the key from this file: save the one that just worked.
        ( umask 077; printf %s "$KEY" > logs/license_key.txt ) 2>/dev/null \
            || echo "Could not save the license key to logs/license_key.txt (check the file's owner)."
    fi
    LOGIN="${ANSWER#valid}"; LOGIN="${LOGIN# }"
    if [ -n "$LOGIN" ]; then
        set -- $LOGIN   # user token host
        REGISTRY_HOST="$3"
        # Our registry now: the old shared GitHub login (an earlier start) goes from docker's config.
        [ "$REGISTRY_HOST" != "ghcr.io" ] && docker logout ghcr.io >/dev/null 2>&1 || true
        printf %s "$2" | docker login "$REGISTRY_HOST" -u "$1" --password-stdin >/dev/null \
            && echo "Logged in to the farm's image registry." \
            || echo "Could not log in to the image registry — trying without a login."
    elif [ -z "$ANSWER" ]; then
        echo "The license key could not be confirmed right now — pulling without a new login."
    fi
    unset ANSWER LOGIN; set --
else
    echo "No license key found — pulling without a login. Set it with: LICENSE_KEY=<your key> ./start.sh"
fi

# A pull refused because of an old saved login (ghcr.io refuses a stale one even for public images):
# retry with an empty docker config, on the same docker endpoint.
pull_anonymously() {
    local tmp host rc
    tmp="$(mktemp -d)"
    host="$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)"
    if [ -n "$host" ]; then
        DOCKER_CONFIG="$tmp" DOCKER_HOST="$host" docker pull "$1"; rc=$?
    else
        DOCKER_CONFIG="$tmp" docker pull "$1"; rc=$?
    fi
    rm -rf "$tmp"
    return $rc
}

echo "Pulling latest images..."
for img in agent dashboard-backend dashboard-frontend; do
    ref="registry.flux-ai.si/flux-ai-si/$img:latest"
    if [ -n "${REGISTRY_HOST:-}" ] && [ "$REGISTRY_HOST" != "ghcr.io" ]; then
        # Our registry, with this licence's own login: the image already has the name the compose file expects.
        docker pull "$ref" && continue
        echo "Could not download the farm's images from the Flux AI registry (see the message above)."
        echo "Check the internet connection, that Docker is running, and that the license is active."
        exit 1
    fi
    # An older licence server's GitHub login: from GitHub, then given our name.
    src="ghcr.io/flux-ai-si/$img:latest"
    { docker pull "$src" || pull_anonymously "$src"; } && docker tag "$src" "$ref" && continue
    false || {
        echo "Could not download the farm's images (see the message above)."
        echo "Check the internet connection and that Docker is running. The images need a valid license key:"
        echo "  LICENSE_KEY=<your key> ./start.sh"
        exit 1
    }
done

echo "Tagging images..."
docker tag registry.flux-ai.si/flux-ai-si/agent:latest agentfarm-coder
docker tag registry.flux-ai.si/flux-ai-si/agent:latest agentfarm-reviewer
docker tag registry.flux-ai.si/flux-ai-si/agent:latest agentfarm-planner
docker tag registry.flux-ai.si/flux-ai-si/agent:latest agentfarm-auditor

docker compose up -d dashboard-db dashboard-backend dashboard-frontend

if command -v python3 >/dev/null 2>&1; then
    pkill -f "python3 host_bridge.py" 2>/dev/null || true
    nohup python3 host_bridge.py > logs/host_bridge.log 2>&1 &
fi

echo ""
echo "Dashboard running at http://localhost:5174"
echo ""

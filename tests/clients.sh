#!/bin/bash
# Uses the agent with the real clients and a local S3 server.
set -euo pipefail
cd "$(dirname "$0")"
../build.sh bin

readonly name=sprinters-agent-test-$$
readonly address=169.254.31.85:31385
trap 'docker rm -f $name $name-s3 $name-agent $name-buildkit > /dev/null 2>&1 || true' EXIT

docker build -q -t sprinters-agent-clients clients > /dev/null

# All containers share one network, like the containers of a job
docker run -d --name "$name" --cap-add NET_ADMIN --add-host cache-test.s3.test:127.0.0.1 sprinters-agent-clients \
  node console.mjs > /dev/null

echo '{"identities": [{"name": "test", "credentials": [{"accessKey": "test", "secretKey": "secret"}],
  "actions": ["Admin", "Read", "Write", "List"]}]}' > "/tmp/$name.json"
docker create --name "$name-s3" --network "container:$name" chrislusf/seaweedfs:4.59 \
  server -s3 -s3.config=/s3.json -s3.domainName=s3.test -ip=127.0.0.1 -volume.max=20 -master.volumeSizeLimitMB=100 > /dev/null
docker cp -q "/tmp/$name.json" "$name-s3:/s3.json"
rm "/tmp/$name.json"
docker start "$name-s3" > /dev/null

docker run -d --name "$name-agent" --network "container:$name" --cap-add NET_ADMIN \
  -v "$PWD/../target/bin/sprinters-agent:/sprinters-agent:ro" -e CACHE_ACCESS_URL=http://127.0.0.1:8099 -e AGENT_GITHUB_KEYS_URL=http://127.0.0.1:8099/keys \
  -e AGENT_S3_ENDPOINT=cache-test.s3.test:8333 sprinters-agent-clients /sprinters-agent > /dev/null

weed_shell() {
  docker exec "$name-s3" sh -c "echo '$1' | weed shell" 2> /dev/null || true
}
for ((i = 0; ; i++)); do
  weed_shell "s3.bucket.create -name cache-test" > /dev/null
  buckets=$(weed_shell "s3.bucket.list")
  [[ "$buckets" != *cache-test* ]] || break
  [ $i -lt 30 ] || { echo "$buckets"; docker logs "$name-s3" 2>&1 | tail -20; exit 1; }
  sleep 1
done

show_logs() {
  echo "The agent said:"
  docker logs "$name-agent" 2>&1 | tail -40
}
trap 'show_logs' ERR

# BuildKit also reads from it which branches it may use
token=$(docker exec "$name" node -p "JSON.parse(fs.readFileSync('job-token.json')).token")
in_job() {
  docker exec -e ACTIONS_RESULTS_URL="http://$address/" -e ACTIONS_RUNTIME_TOKEN="$token" -e ACTIONS_CACHE_SERVICE_V2=true "$@"
}

in_job -e RUNNER_TEMP=/tmp "$name" node actions-cache.mjs | tail -5

# sccache speaks Protocol Buffers
in_job -e SCCACHE_GHA_ENABLED=true "$name" sh -ec '
  echo "int main() { return 0; }" > a.c
  sccache gcc -c a.c -o a.o
  sccache --stop-server > /dev/null
  sccache gcc -c a.c -o b.o
  sccache --show-stats | grep -E "Cache hits +1$" > /dev/null || { sccache --show-stats; exit 1; }
  cmp a.o b.o
  echo "sccache works"'

docker run -d --name "$name-buildkit" --privileged --network "container:$name" moby/buildkit:v0.35.2 > /dev/null
readonly gha="type=gha,version=2,url_v2=http://$address/,token=$token,scope=test"
build() {
  docker exec "$name-buildkit" sh -ec "
    mkdir -p /build && cd /build
    printf 'FROM busybox\nRUN dd if=/dev/urandom of=/random bs=1M count=30 && echo built > /b\nRUN echo c > /c\n' > Dockerfile
    buildctl build --progress plain --frontend dockerfile.v0 --local context=. --local dockerfile=. \
      --import-cache '$gha' --export-cache '$gha,mode=max' 2>&1"
}
until docker exec "$name-buildkit" buildctl debug workers > /dev/null 2>&1; do sleep 0.2; done
first=$(build) || { echo "$first"; show_logs; exit 1; }
docker exec "$name-buildkit" buildctl prune --all > /dev/null
second=$(build) || { echo "$second"; show_logs; exit 1; }
[ "$(grep -c '^#.* CACHED$' <<< "$second")" -ge 2 ] || { echo "$second"; show_logs; exit 1; }
echo "Docker works"

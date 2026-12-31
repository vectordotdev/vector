#!/bin/bash
# The emulator serves only HTTPS, with a certificate made at startup that names only loopback
# addresses. The tests reach it by its compose service name, so bridge plain HTTP on port 4566
# to the emulator's HTTPS port on loopback.
#
# The emulator makes new credentials at each start and writes them to
# ~/.aws/emulator/9297/emulator_credentials. That directory is a volume that the test runner
# also mounts, so the tests sign their requests with these credentials.
set -euo pipefail

EMULATOR=https://127.0.0.1:9297
CREDENTIALS="$HOME/.aws/emulator/9297/emulator_credentials"

# Don't let the tests read the credentials of an earlier run before this run replaces them.
rm -f "$CREDENTIALS"

aws-emulator --port 9297 --telemetry off &

for _ in $(seq 60); do
  curl -ksf "$EMULATOR/__admin/health" >/dev/null && break
  sleep 1
done

credential() {
  sed -n "s/^$1 = //p" "$CREDENTIALS" | head -n 1
}

ROOT_ACCESS_KEY_ID="$(credential aws_access_key_id)"
ROOT_SECRET_ACCESS_KEY="$(credential aws_secret_access_key)"

# Firehose refuses delivery streams whose role it can't assume, and drops deliveries that the
# role isn't allowed to write. The SDK crates Vector depends on don't include IAM, so create the
# role that the Firehose tests use here.
iam() {
  curl -ksSf --aws-sigv4 "aws:amz:us-east-1:iam" \
    --user "$ROOT_ACCESS_KEY_ID:$ROOT_SECRET_ACCESS_KEY" "$EMULATOR/" \
    --data-urlencode Version=2010-05-08 "$@"
}
iam --data-urlencode Action=CreateRole --data-urlencode RoleName=firehose-delivery \
  --data-urlencode 'AssumeRolePolicyDocument={"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"firehose.amazonaws.com"},"Action":"sts:AssumeRole"}]}' >/dev/null
iam --data-urlencode Action=PutRolePolicy --data-urlencode RoleName=firehose-delivery \
  --data-urlencode PolicyName=s3 \
  --data-urlencode 'PolicyDocument={"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"s3:*","Resource":"*"}]}' >/dev/null

# Provision separate least-privilege identities for tests that verify per-service credentials
# (e.g., aws_s3 using distinct S3 and SQS credentials).
create_user_profile() {
  local user="$1"
  local action="$2"
  iam --data-urlencode Action=CreateUser --data-urlencode "UserName=$user" >/dev/null
  iam --data-urlencode Action=PutUserPolicy --data-urlencode "UserName=$user" \
    --data-urlencode "PolicyName=$user" \
    --data-urlencode "PolicyDocument={\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":\"$action\",\"Resource\":\"*\"}]}" >/dev/null
  local response access_key secret_key
  response="$(iam --data-urlencode Action=CreateAccessKey --data-urlencode "UserName=$user")"
  access_key="$(sed -n 's/.*<AccessKeyId>\([^<]*\)<\/AccessKeyId>.*/\1/p' <<<"$response")"
  secret_key="$(sed -n 's/.*<SecretAccessKey>\([^<]*\)<\/SecretAccessKey>.*/\1/p' <<<"$response")"
  if [[ -z "$access_key" || -z "$secret_key" ]]; then
    echo "Failed to parse access key for IAM user $user" >&2
    exit 1
  fi
  printf '\n[%s]\naws_access_key_id = %s\naws_secret_access_key = %s\n' \
    "$user" "$access_key" "$secret_key" >>"$CREDENTIALS"
}
create_user_profile s3-only 's3:*'
create_user_profile sqs-only 'sqs:*'

socat TCP-LISTEN:4566,fork,reuseaddr "OPENSSL:127.0.0.1:9297,verify=0,snihost=localhost" &

# Exit as soon as either process exits, so a crash fails the test run.
wait -n

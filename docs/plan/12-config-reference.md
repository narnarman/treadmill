# 12. 설정 참조 초안

`treadmill.toml`의 전체 초안이다. 대상 레포의 루트에 두며 보호 경로다. 엔진은 base 브랜치의 것만 읽는다.

상태 표시: 각 절 제목 옆의 마일스톤에서 그 절이 구현된다. 키 이름과 기본값은 구현하면서 바뀔 수 있고, 바뀌면 이 문서를 먼저 고친다. 기본값 중 "실측 후 결정"은 M2의 시연 결과로 정한다.

```toml
version = 1

# ── 캠페인 ───────────────────────────────────────────── M0
[campaign]
name = "trpg-engine"                 # 상태 디렉터리 이름으로도 쓰임. [a-z0-9-]
mission_file = ".treadmill/MISSION.md"
base_branch = "main"
language = "ko"                      # 엔진이 쓰는 커밋·PR·보고서 틀과 에이전트 지시의 언어

# ── 예산 ─────────────────────────────────────────────── M1
[budget.iteration]
wall_clock = "2h"                    # 실측 후 결정
cost_usd = 5.0                       # 실측 후 결정. 0이면 비용 한도 없음
tokens = 0                           # 0이면 한도 없음
agent_runs = 12

[budget.phase.build]
wall_clock = "90m"
agent_runs = 8

[budget.daily]                       # 24시간 창
cost_usd = 30.0
iterations = 40

# ── 루프 제어 ────────────────────────────────────────── M0, M1
[loop]
max_phase_attempts = 3               # 한 단계의 시도 상한. 첫 시작 포함
breaker_threshold = 3                # 연속 실패 시 정지
breaker_auto_reset = false
backoff_initial = "1m"
backoff_max = "1h"
item_max_attempts = 2                # 같은 작업 항목 실패 시 격리
kind_max_streak = 3                  # 같은 종류 연속 상한
backlog_min = 5                      # 이보다 적으면 발굴

[loop.no_progress]
unchanged_tree = 2                   # 변경 없는 시도 연속 횟수
same_failure = 3                     # 같은 실패 지문 연속 횟수
oscillation = true                   # 이미 본 트리로 돌아가면 중단

# ── 실행기 ───────────────────────────────────────────── M2, M5
[executor.cloud]
kind = "command"
preset = "claude-code"               # 프리셋이 argv, 사용량 추출기, 한도 패턴을 제공
env_allow = ["ANTHROPIC_API_KEY"]
timeout = "45m"
idle_timeout = "10m"

[executor.local]
kind = "openai-compat"
base_url = "http://127.0.0.1:11434/v1"
model = "…"
context_window = 32768
max_turns = 60
timeout = "60m"
idle_timeout = "5m"
concurrency = 1

[phase.plan]
executor = "cloud"
[phase.build]
executor = "local"
[phase.feedback]
executor = "local"

# ── 게이트 ───────────────────────────────────────────── M1
[[gate]]
name = "build"
run = "cargo build --all-targets"
stage = "build"
required = true
timeout = "10m"

[[gate]]
name = "test"
run = "cargo test --workspace"
stage = "build"
required = true
timeout = "20m"
retries = 0

# ── 실험과 지표 ──────────────────────────────────────── M2
[[experiment]]
name = "playthrough"
run = ".treadmill/oracle/playthrough.sh"
timeout = "30m"
trials = 8
parallel = 4
metrics_file = "metrics.json"

[[metric]]
name = "playthrough.completion_rate"
direction = "up"
aggregate = "mean"
ratchet = true
tolerance = 0.02

[[metric]]
name = "tests.count"                 # 내장 지표
direction = "up"
ratchet = true

# ── 포지 ─────────────────────────────────────────────── M2, M3
[forge]
kind = "github"                      # local | github
repo = "owner/name"
token_env = "TREADMILL_FORGE_TOKEN"  # 값이 아니라 환경 변수 이름
control_issue = 1                    # 정지 라벨과 상태 보고에 쓰는 이슈(선택)

# ── 머지 ─────────────────────────────────────────────── M2, M3
[merge]
mode = "review"                      # auto | review | dry-run
method = "squash"
require_ci = true
ci_timeout = "1h"
max_open_changes = 1
max_changed_lines = 800
max_changed_files = 40
dependencies = "review"              # allow | review | deny
auto_revert = true
branch_prefix = "treadmill/"
failed_branch_retention = "7d"
protected_paths = []                 # 기본 보호 경로에 더할 것
test_removal_limit = 0               # 지우거나 끈 테스트 수가 이를 넘으면 사람에게

# ── 샌드박스 ─────────────────────────────────────────── M6
[sandbox]
kind = "bwrap"                       # none | bwrap | podman
network = "deny"                     # deny | allowlist | host
allow_hosts = []
memory_max = "8G"
cpu_quota = "400%"
tasks_max = 512
image = ""                           # podman일 때
env_allow = []                       # 게이트와 실험에 넘길 환경 변수

# ── 하트비트와 알림 ──────────────────────────────────── M4
[heartbeat]
beat_interval = "10s"
tick_max = "0"                       # 0이면 틱 시간 제한 없음(예산이 제한)

[deadman]
no_progress = "6h"
max_wait = "24h"

[notify]
webhook_env = "TREADMILL_WEBHOOK_URL"
on = ["halted", "escalated", "deadman", "reverted"]

# ── 원장 ─────────────────────────────────────────────── M0, M3
[ledger]
segment_max = "16MiB"
mirror = "branch"                    # none | branch
mirror_branch = "treadmill/ledger"
```

## 검증 규칙

설정을 읽을 때 다음을 검사하고, 어기면 실행하지 않는다.

- 모르는 키는 오류다. 오타가 조용히 무시되지 않게 한다.
- `merge.mode = "auto"`인데 필수 게이트가 없으면 오류다.
- `merge.mode = "auto"`이고 `sandbox.kind = "none"`이면 오류다. `i_understand_the_risk = true`로만 풀 수 있다.
- `ratchet = true`인 지표는 어느 실험이나 내장 지표가 실제로 내놓아야 한다. 첫 기준선 측정에서 확인한다.
- 시간과 크기 값은 단위가 붙은 문자열이다. 단위 없는 숫자는 오류다.
- 실행기의 `timeout`이 단계 예산보다 크면 경고다.
- 시크릿 값이 설정 파일에 직접 들어 있는 것으로 보이면(토큰 형식 탐지) 오류다.

## 명령행에서 덮어쓰기

운영자는 일부 값을 명령행이나 환경 변수로 덮어쓸 수 있다. 덮어쓸 수 있는 것은 **더 안전한 방향**뿐이다. 예산을 줄이거나 병합 모드를 `review`나 `dry-run`으로 낮추는 것은 되고, 그 반대는 설정 파일의 변경(사람이 승인한 PR)으로만 한다.

## 상태 디렉터리 위치

우선순위 순이다.

1. `--state-dir` 옵션
2. `TREADMILL_STATE_DIR` 환경 변수
3. systemd가 준 `STATE_DIRECTORY` 아래의 `<캠페인 이름>`
4. `$XDG_STATE_HOME/treadmill/<캠페인 이름>`, 없으면 `~/.local/state/treadmill/<캠페인 이름>`

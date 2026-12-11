# CLI 안내 (M1 기준)

M1까지 쓸 수 있는 명령과 그 약속을 정리한다. 루프 자체(틱, 실행기, PR)는 M2 이후에 들어온다. 지금 있는 것은 그 루프가 올라설 바닥이다. 캠페인을 만들고, 어디까지 왔는지 읽고, 멈추고 풀고, 원장을 검사한다. 설정 파일을 확인하고, 게이트를 엔진이 돌리는 방식 그대로 돌려 본다.

| 명령 | 하는 일 | 필요한 것 |
|---|---|---|
| `init`, `status`, `pause`, `resume` | 캠페인 만들기, 읽기, 멈추기, 풀기 | 캠페인(상태 디렉터리) |
| `ledger verify`, `ledger accept-loss` | 원장 검사와 유실 받아들이기 | 캠페인 |
| `config check` | 설정 파일 확인 | 설정 파일 |
| `gate list`, `gate run` | 게이트 목록과 실행 | 설정 파일 |

`config`와 `gate` 명령은 캠페인이 없어도 된다. 원장을 읽지도 쓰지도 않는다.

## 빌드

```
cargo build --release
./target/release/treadmill --help
```

Rust 1.89 이상이 필요하다. Linux에서만 시험했다.

## 캠페인 위치

캠페인 하나는 상태 디렉터리 하나다. 위치는 아래 순서로 정한다.

1. `--state-dir <DIR>` 옵션
2. `TREADMILL_STATE_DIR` 환경 변수
3. systemd가 준 `STATE_DIRECTORY`(여러 개면 첫째) 아래의 `<캠페인 이름>`
4. `$XDG_STATE_HOME/treadmill/<캠페인 이름>`
5. `~/.local/state/treadmill/<캠페인 이름>`

3번부터는 캠페인 이름이 필요하다. `--campaign <NAME>`이나 `TREADMILL_CAMPAIGN`으로 준다. 이름은 소문자, 숫자, 하이픈으로 1자에서 63자이고 문자나 숫자로 시작한다. 두 옵션은 하위 명령 앞뒤 어디에 써도 된다.

상태 디렉터리는 로컬 파일 시스템에 둔다. NFS에서는 잠금과 `fsync`의 보장이 약하다.

```
<상태 디렉터리>/
  lock                                  실행 락. 지우지 않는다.
  ledger/
    journal-00000000000000000001.jsonl  저널 세그먼트. 이름은 첫 기록의 순번.
    state.json                          상태 사본. 사람과 도구가 읽는 파일.
    torn-<순번>.bin                     잘라 낸 미완성 기록의 보관본(있을 때만).
```

## 명령

### init

```
treadmill init --campaign demo --mission "로컬 LLM으로 TRPG 엔진 만들기"
```

캠페인을 만든다. 저널의 첫 기록 `campaign.created`가 된다. 캠페인은 한 번만 만들 수 있다. 이미 있으면 종료 코드 6으로 거절하고 아무것도 바꾸지 않는다.

### status

```
treadmill status --campaign demo
treadmill status --campaign demo --json
```

읽기만 한다. 락을 오래 잡지 않고 파일을 고치지 않으므로 엔진이 도는 중에도 안전하다. 저널을 처음부터 재생해 상태를 만들고, 그 상태에서 엔진이 다음에 할 일(`next`)을 함께 보여 준다. 시작만 있고 끝이 없는 단계가 있으면 `take over build of iteration 1 (attempt 2)`처럼 이어받기 계획이 나온다.

경고는 표준 오류로, `--json`에서는 `warnings` 배열로 나온다.

### pause, resume

```
treadmill pause --campaign demo --reason "주말 점검"
treadmill resume --campaign demo
```

`pause`는 새 작업이 시작되지 않게 한다. `resume`은 일시정지나 정지(halted)를 푼다. 차단기로 정지했던 캠페인은 관찰 상태로 돌아온다. 다음 이터레이션이 또 실패하면 바로 다시 정지한다.

같은 명령을 두 번 내려도 오류가 아니다. 이미 그 상태면 그렇다고 알리고 아무것도 기록하지 않는다. 정지된 캠페인에 `pause`를 내리면 종료 코드 6이다.

엔진이 락을 잡고 있는 동안에는 종료 코드 5로 거절한다. 실행 중인 엔진에 요청을 전달하는 제어 채널은 M2에서 들어온다.

### ledger verify

```
treadmill ledger verify --campaign demo
```

모든 기록의 해시와 사슬, 세그먼트 이름과 순번을 검사한다. 읽기만 한다. 상태 사본이 있으면 거기 적힌 마지막 확인 기록이 저널에 아직 있는지도 본다.

### ledger accept-loss

```
treadmill ledger accept-loss --campaign demo
treadmill ledger accept-loss --campaign demo --confirm
```

확인된 적 있는 기록이 저널에서 사라졌을 때 쓰는 출구다. `--confirm` 없이 실행하면 무엇을 포기하게 되는지만 알려 준다. `--confirm`을 주면 남은 저널에서 계속하기로 하고, 그 사실을 `ledger.rewound` 기록으로 남긴다.

### config check

```
treadmill config check
treadmill config check --config path/to/treadmill.toml
```

설정 파일을 읽고 검사한 뒤, 엔진이 **어떻게 이해했는지**를 보여 준다. 받는 키와 규칙은 [계획서 12](../plan/12-config-reference.md)에 있다. 파일 위치는 `--config`, 환경 변수 `TREADMILL_CONFIG`, 현재 디렉터리의 `treadmill.toml` 순으로 정한다. 이 저장소 루트의 [treadmill.toml](../../treadmill.toml)이 동작하는 예시다.

```
config      treadmill.toml: ok
campaign    demo (base branch main, mission in .treadmill/MISSION.md)
gates       4: build, unit, lint (optional), e2e (experiment)
budget      iteration: wall clock 2h, 12 agent runs
            daily: cost $30.00, 40 iterations
loop        3 attempts per phase, halt after 3 failed iterations in a row, pause 1m to 1h after a failure
no progress unchanged tree: 2 in a row, same failure: 3 in a row, oscillation: on
executors   cloud: preset claude-code v1, runs `claude -p --output-format stream-json --verbose --permission-mode acceptEdits`, prompt by stdin, usage from claude-json, at most 45m and 15m of silence, also sees ANTHROPIC_API_KEY
            local: runs `./agent.sh {prompt_file}`, prompt by file, usage from nothing (time only), at most 20m
phases      plan: cloud, build: local, feedback: cloud
```

`executors` 줄은 프리셋과 설정을 합친 **최종 명령줄**이다. 에이전트로 무엇이 실행되는지는 이 줄을 보면 된다. 실행기가 없으면 `executors   none`이고, 그 설정으로는 게이트만 돌릴 수 있다.

문제가 있으면 찾은 것을 전부 키 경로와 함께 표준 오류에 적고 종료 코드 2로 끝난다. 모르는 키(오타 포함)와 TOML 문법 오류는 줄과 칸을 알려 준다. 토큰처럼 보이는 값이 들어 있으면 값을 다시 찍지 않고 키 경로만 알려 준다.

통과했지만 다시 볼 만한 것은 경고로 알린다.

- 필수 게이트가 하나도 없다.
- 예산이 하나도 없다.
- 토큰 한도나 비용 한도가 있는데, 쓰이는 실행기가 그것을 보고하지 않는다. 그 한도는 그 실행기가 쓴 것을 보지 못한다. `usage_parser = "none"`인 실행기는 토큰도 비용도 보고하지 않고, `codex-jsonl`은 비용을 보고하지 않는다. 이런 실행기에는 시간(`wall_clock`)과 실행 횟수(`agent_runs`) 한도를 건다.
- 어느 단계도 쓰지 않는 실행기가 있다.

### gate list

```
treadmill gate list
treadmill gate list --json
```

게이트를 선언한 순서대로 보여 준다. 이 순서가 실행 순서다.

```
NAME   STAGE       REQUIRED  TIMEOUT   RETRIES  PARALLEL  COMMAND
build  build       yes       10m       0        no        cargo build --all-targets
unit   build       yes       20m       0        yes       cargo test --workspace
lint   build       no        10m       0        yes       cargo clippy
e2e    experiment  yes       30m       0        no        ./scripts/e2e.sh
```

### gate run

```
treadmill gate run                       # 모든 게이트
treadmill gate run --stage build         # build 단계의 게이트만
treadmill gate run unit lint             # 이름으로 고르기
treadmill gate run --workdir ../worktree --time-limit 30m --keep-going
treadmill gate run --json
```

게이트를 엔진이 돌리는 방식 그대로 돌리고 판정을 낸다. 필수 게이트가 모두 통과하면 종료 코드 0, 아니면 1이다. 게이트를 고치거나 새로 쓸 때, 그리고 "엔진 안에서는 왜 실패하지?"를 볼 때 쓴다.

```
build  passed   0.0s
unit   FAILED   exited with code 1, 0.0s
lint   passed   optional, 0.0s
e2e    not run  the required gate "unit" failed

--- unit: the end of its stdout ---
test parser ... FAILED

verdict  fail: unit failed; e2e not run
failure  ec3d98a5b146d21a  (the same value means the same failure)
took     0.0s
output   /tmp/treadmill-gates-4242-1796950000000000
```

돌리는 방식은 다음과 같다. 근거는 [계획서 07](../plan/07-experiments-and-oracle.md) 2.1절에 있다.

- 명령은 `/bin/sh -c`로, 작업 트리에서 실행한다. 작업 트리는 `--workdir`이고, 없으면 설정 파일이 있는 디렉터리다.
- **환경 변수는 비운 채 시작한다.** `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`, `TMPDIR`만 넘어가고, 더 필요한 것은 설정의 `sandbox.env_allow`에 이름을 적는다. 셸에서는 되는데 여기서 실패한다면 대개 이 때문이다. 게이트는 `TREADMILL_GATE`에서 자기 이름을 읽을 수 있다. 표준 입력은 비어 있다.
- 게이트마다 프로세스 그룹을 따로 만든다. 타임아웃, 유휴 시간, 출력 상한 중 하나에 닿으면 그룹 전체에 `SIGTERM`을 보내고 10초 뒤 `SIGKILL`을 보낸다. 게이트가 띄운 도우미 프로세스도 함께 끝난다. `setsid`로 새 세션을 만들어 나간 프로세스는 잡지 못한다.
- 선언한 순서대로 돌고, 이웃한 `parallel = true` 게이트끼리만 동시에 돈다.
- 필수 게이트가 실패하면 뒤의 게이트는 돌리지 않는다(`not run`). `--keep-going`을 주면 끝까지 돌린다.
- `--time-limit`은 실행 전체에 주는 시간이다. 각 게이트의 타임아웃은 남은 시간으로 잘리고, 시간이 다 되면 남은 게이트는 돌리지 않는다.
- 이름을 주면 `--stage`와 상관없이 그 게이트만 돈다. 순서는 명령행이 아니라 설정의 순서다.

출력은 게이트와 시도마다 `<이름>.<시도>.stdout`, `<이름>.<시도>.stderr` 파일로 남는다. 위치는 `--out-dir`이고, 없으면 임시 디렉터리 아래에 소유자만 읽을 수 있는 새 디렉터리를 만들어 마지막 줄에 알려 준다. 이 디렉터리는 지우지 않는다. 스트림마다 1MiB까지 남기고 넘으면 머리와 꼬리를 남긴다. 화면에는 실패한 게이트의 출력 끝부분만 보여 주며, 터미널 제어 문자는 걸러 낸다.

`failure`는 실패의 지문이다. 시각, 소요 시간, 주소, 절대 경로처럼 실행마다 달라지는 부분을 걸러 낸 뒤의 해시라서, 두 번의 실행에서 값이 같으면 같은 모양으로 실패한 것이다. 엔진은 이 값으로 "고치고 실패하고"의 반복을 알아챈다.

`--json`은 같은 내용을 기계가 읽는 형태로 낸다. `report.verdict.verdict`가 `pass` 또는 `fail`이고, `report.results[]`에 게이트별 `status`(`passed`, `flaky`, `failed`, `not_run`)와 시도별 종료 종류(`exited`, `signaled`, `timed_out`, `stalled`, `output_limit`, `cancelled`), 종료 코드, 소요 시간, 출력 파일 경로가 들어 있다.

**중간에 멈추기.** `Ctrl-C`(`SIGINT`), `SIGTERM`, `SIGHUP`을 받으면 돌고 있는 게이트를 위와 같은 방법으로 끝내고, 그때까지의 결과를 출력한 뒤 종료 코드 1로 끝난다. 게이트 프로세스를 남기지 않기 위해 시그널을 한 번 더 보내도 바로 죽지 않는다. 늦어도 유예 시간(10초) 안에 끝난다.

## 종료 코드

| 코드 | 뜻 |
|---|---|
| 0 | 성공. `gate run`에서는 필수 게이트가 모두 통과 |
| 1 | 그 밖의 실패(입출력 오류 등). `gate run`에서는 게이트가 통과하지 못했거나 중간에 멈춤 |
| 2 | 사용법이나 환경이 잘못됨. 설정 파일이 없거나 받아들일 수 없는 경우 포함 |
| 3 | 원장이 손상됐거나, 기록이 사라졌거나, 더 새 버전이 필요함 |
| 4 | 예약. 틱이 정지된 캠페인을 만났을 때 쓴다(M2) |
| 5 | 다른 treadmill 프로세스가 캠페인을 쓰는 중 |
| 6 | 캠페인의 상태가 그 명령을 허용하지 않음 |

## 원장에 문제가 생겼을 때

엔진은 세 경우를 구분한다. 구분 기준과 근거는 [계획서 02](../plan/02-ledger-and-resume.md)에 있다.

**미완성 기록(찢긴 꼬리).** 기록을 쓰는 도중에 프로세스가 죽으면 마지막 세그먼트 끝에 줄바꿈 없는 조각이 남는다. 손상이 아니다. 그 기록은 확인 응답이 나간 적이 없다. `status`는 경고만 하고, 다음에 쓰는 명령이 조각을 잘라 `torn-<순번>.bin`으로 보관한 뒤 `ledger.repaired`를 기록하고 계속한다. 사람이 할 일은 없다.

**손상.** 확인된 기록의 바이트가 바뀌었거나, 기록이 중간에서 빠졌거나, 세그먼트가 없어졌다. 모든 명령이 종료 코드 3으로 멈추고 파일과 위치를 알려 준다. 아무것도 고치지 않는다. 사본에서 `ledger/` 디렉터리를 복원한다.

**유실.** 저널 자체는 멀쩡한데 상태 사본이 기억하는 기록보다 일찍 끝난다. 파일이 잘렸거나 옛 사본으로 되돌려진 경우다. 읽기는 되고(`status`가 경고한다) 쓰기는 종료 코드 3으로 거절한다. 복원할 수 있으면 복원하고, 없으면 `ledger accept-loss --confirm`으로 받아들인다. 엔진의 스텝은 바깥 세계를 먼저 확인하고 적용하도록 설계되므로, 받아들인 뒤에도 같은 PR을 두 번 만드는 일은 없어야 한다.

`state.json`이 깨져서 읽을 수 없으면 쓰는 명령이 종료 코드 3으로 멈춘다. 이 파일은 저널에서 다시 만들 수 있으므로 지워도 된다. 다만 지우면 그 한 번은 유실 검사를 건너뛴다.

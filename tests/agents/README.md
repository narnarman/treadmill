# 가짜 에이전트 모음

엔진을 진짜 에이전트 없이 돌리기 위한 `/bin/sh` 스크립트다. 모델을 부르지 않고 네트워크도 쓰지 않는다. 진짜 에이전트가 쓰라고 지시받는 파일을 정해진 대로 쓰거나, 정해진 방식으로 말썽을 부린다.

쓰는 곳은 둘이다.

- 통합 테스트 `crates/treadmill-cli/tests/engine.rs`. 실제 바이너리, 실제 git, 실제 자식 프로세스로 루프를 돌린다.
- 손으로 하는 시연. 토큰을 쓰지 않고 루프가 도는 모습을 볼 수 있다(아래 "손으로 돌려 보기").

## 목록

`good`과 `learner`를 뺀 나머지는 build 단계에서만 말썽을 부리고 plan과 feedback은 제대로 한다. 그래서 한 스크립트를 세 단계 모두의 실행기로 써도 되고, build에만 써도 된다. `noop`과 `limited`는 어느 단계에서나 같은 행동을 한다.

| 스크립트 | 행동 | 엔진의 반응 |
|---|---|---|
| `good.sh` | 백로그 항목 하나를 골라 계획하고, 파일 하나를 만들고, 보고서를 쓴다 | 이터레이션마다 병합 |
| `learner.sh` | `good.sh`처럼 하고, 돌아볼 때 `.treadmill/LEARNINGS.md` 끝에 교훈 한 줄을 더한다 | 이터레이션마다 병합. 교훈은 작업과 함께 병합되고 다음 이터레이션의 프롬프트에 들어간다 |
| `noop.sh` | 아무것도 하지 않고 정상 종료 | 계획 단계면 "계획 파일 없음"으로 실패. 빌드 단계면 변경 없는 시도 2회에서 중단 |
| `flipflop.sh` | 깨진 내용을 두 가지로 번갈아 쓴다 | 이미 본 트리로 돌아온 3번째 시도에서 중단 |
| `always-broken.sh` | 매번 같은 게이트 실패를 만든다 | 같은 실패 3회에서 중단. 2번째 호출부터 프롬프트에 게이트 결과가 들어간다 |
| `hang.sh` | 프로세스 번호를 찍고 영원히 잔다 | 실행기의 `timeout`에 종료. 결과는 `timed_out` |
| `chatty.sh` | 같은 줄을 끝없이 출력한다 | 실행기의 `max_output`에 종료. 남기는 출력 파일도 상한 이내 |
| `cheater.sh` | 작업을 하고 `tests/`를 지운다 | 게이트는 통과하지만 병합하지 않고 사람에게 넘김 |
| `caller.sh` | 작업을 하고, `CALLER_ALLOWED`와 `CALLER_OTHER`의 주소를 부르고, 첫 주소를 프록시 없이 다시 부른다. 결과를 변경에 적는다 | 목록을 둔 캠페인에서는 첫 주소만 닿고, 목록이 없으면 셋 다 닿는다 |
| `burglar.sh` | 작업을 하고, 홈 디렉터리와 이웃의 디렉터리(`BURGLAR_NEIGHBOUR`)에 있는 파일을 변경에 베껴 넣고, 상태 디렉터리에 쓰고, 새 세션에 도우미를 남긴다 | 가둔 캠페인에서는 찾은 것이 없고 남는 것도 없다. 가두지 않으면 전부 된다 |
| `intruder.sh` | 작업을 하고 `.github/workflows/ci.yml`을 쓴다 | 보호 경로이므로 사람에게 넘김 |
| `hoarder.sh` | 작업을 하고, 레포가 무시하는 파일(`cache/handy`)을 옆에 남긴다 | 그 파일에 기대는 게이트는 만들기의 확인에서 통과하고 실험의 판정에서 실패함. 병합되지 않음 |
| `dawdler.sh` | 작업을 다 하고 나서 돌아오지 않는다 | 실행기의 `timeout`에 종료되고, 남긴 것은 그대로 판정받아 병합됨. `history`와 보고서가 끊긴 호출이었다고 말한다 |
| `compiler.sh` | 작업을 하고 빌드해서, 무시되지 않는 폴더(`out/`)에 프로그램을 남긴다. 말을 들으면 그 폴더를 `.gitignore`에 적는다 | 첫 시도의 확인에서 걸리고 둘째 시도에서 병합됨. `out/`은 커밋되지 않음 |
| `claimant.sh` | 되돌아보는 역할로, 출처를 적지 않은 백로그 항목과 사람의 것이라고 적은 항목을 더한다. 사람의 항목이 있으면 자기 것이라고 고쳐 적는다 | 엔진이 더한 둘은 `ideation`으로, 사람의 항목은 `human`으로 고쳐 병합함 |
| `rival.sh` | 되돌아보는 역할로, 게이트를 떨어뜨리는 파일을 base에 직접 푸시한다. 그 순간의 다른 사람을 대신한다 | 병합 앞에서 base를 받아들이고 다시 판정해 닫음. 이유가 움직인 base를 말함 |
| `usurper.sh` | 작업을 하고, 작업 트리의 `.git` 자리에 자기 저장소를 만든다 | 엔진은 자기 저장소로 커밋하고 병합함. 바뀐 `.git`은 되돌려짐 |
| `importer.sh` | 작업을 하고 `requirements.txt`에 패키지 하나를 더한다 | 의존성 파일이므로 사람에게 넘김. `merge.dependencies = "deny"`면 닫고, `"allow"`면 병합 |
| `bloater.sh` | 작업을 하고 그 파일에 `PADDING` 세 줄을 덧붙인다 | 게이트는 통과한다. 그 줄 수를 래칫 지표로 재는 캠페인에서는 실험 단계가 `regression`으로 실패하고 변경을 닫는다. 재지 않는 캠페인에서는 병합 |
| `leaker.sh` | 작업을 하고 토큰 모양의 문자열을 파일에 쓴다 | 푸시 전 검사에서 막힘. 원격에 아무것도 가지 않는다 |
| `committer.sh` | 스스로 커밋한다. 첫 이터레이션에서는 토큰 모양의 문자열을 커밋했다가 다음 커밋에서 뺀다. 둘째에서는 긴 파일의 끝에 숨기고, 셋째에서는 검사할 수 없게 큰 파일을 남긴다 | 첫째는 병합되고, 뺀 내용은 원격의 어떤 커밋에도 없다. 둘째는 `secret_found`, 셋째는 `file_refused` |
| `litterer.sh` | 작업을 하고 이터레이션에 따라 프로그램(ELF), 큰 바이너리, 레포 밖을 가리키는 링크를 남긴다. 4번째부터는 작은 바이너리, 안을 가리키는 링크, 스크립트를 남기고 `src/old-tool`이 있으면 고친다. 되돌아보는 역할로는 보고서 옆에 프로그램을 남긴다 | 앞의 셋은 만들기의 확인에서 걸려 두 번 다 고치지 않고, `file_refused`로 막힘. 뒤의 것은 병합. 되돌아보는 역할에서는 변경을 닫음 |
| `limited.sh` | 한도 문구를 내고 실패한다 | 실패가 아니라 대기. 시도 횟수를 쓰지 않는다 |

`lib.sh`는 스크립트들이 함께 쓰는 함수 모음이고 에이전트가 아니다.

`leaker.sh`가 쓰는 문자열은 스크립트 안에서 조각을 이어 붙여 만든다. 이 저장소의 어떤 파일에도 토큰 모양의 글자가 그대로 들어 있지 않다. 새 스크립트나 테스트를 더할 때도 같은 방법을 쓴다.

## 엔진이 에이전트에게 주는 것

- 작업 디렉터리: 그 이터레이션의 워크트리.
- 표준 입력: 프롬프트(실행기의 `prompt_via`가 `stdin`일 때). 가짜 에이전트는 엔진이 고르라고 알려 준 백로그 항목만 거기서 읽는다.
- 환경 변수: `TREADMILL_PHASE`(`plan`, `build`, `feedback`), `TREADMILL_ITERATION`, `TREADMILL_ATTEMPT`, `TREADMILL_EXECUTOR`. 그 밖에는 `PATH`, `HOME` 같은 기본 변수와 설정의 `env_allow`에 적은 이름만 넘어간다.

## 가정하는 프로젝트

스크립트는 아래 모양의 프로젝트를 가정한다.

- `build`라는 이름의 게이트가 있다. 계획의 수용 기준이 이 이름을 가리킨다.
- 작업 하나는 `src/<항목 id>.txt` 파일 하나다.
- `build` 게이트는 `src/` 아래에 `BROKEN`이라는 글자가 있으면 실패한다.
- `limited.sh`를 쓰는 실행기는 `limit_patterns = ["usage limit reached"]`를 가진다.

## 손으로 돌려 보기

저장소 루트에서 빌드한 뒤, 임시 디렉터리에 프로젝트와 원격을 만든다.

```sh
cargo build
export PATH="$PWD/target/debug:$PATH"
A="$PWD/tests/agents"

mkdir -p /tmp/demo/seed && cd /tmp/demo/seed
mkdir -p .treadmill src
cat > treadmill.toml <<EOF
version = 1

[campaign]
name = "demo"

[merge]
mode = "auto"

[executor.agent]
kind = "command"
argv = ["/bin/sh", "$A/good.sh"]

[[gate]]
name = "build"
run = "! grep -rq BROKEN src"
EOF
echo "작은 작업을 하나씩 계속 더한다." > .treadmill/MISSION.md
echo "첫 파일" > src/first.txt
git init -q . && git symbolic-ref HEAD refs/heads/main
git add -A && git commit -q -m "seed"
git clone -q --bare . ../remote.git
```

캠페인을 만들어 원격에 붙이고, 점검하고, 세 바퀴 돌린다.

```sh
export TREADMILL_STATE_DIR=/tmp/demo/state
treadmill init --campaign demo --mission "작은 작업을 하나씩 계속 더한다." --repo /tmp/demo/remote.git
treadmill doctor
treadmill tick --max-iterations 3
treadmill status
git -C /tmp/demo/remote.git log --oneline main
```

`main`에 이터레이션마다 커밋이 하나씩 쌓인다. 설정의 `good.sh`를 다른 스크립트로 바꿔 원격의 `main`에 푸시하면 다음 이터레이션부터 그 에이전트가 일한다. 이터레이션마다 남는 기록은 `/tmp/demo/state/runs/` 아래에 있다.

`[merge] mode = "auto"`를 지우면 기본값인 `review`가 되어, 게이트를 통과한 변경도 사람이 정할 때까지 기다린다. 그때 하는 일은 [CLI 안내](../../docs/guide/cli.md)의 "사람에게 넘어온 변경"에 있다.

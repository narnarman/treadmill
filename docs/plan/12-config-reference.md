# 12. 설정 참조 초안

`treadmill.toml`의 전체 초안이다. 대상 레포의 루트에 두며 보호 경로다. 엔진은 base 브랜치의 것만 읽는다.

상태 표시: 각 절 제목 옆의 마일스톤에서 그 절이 구현된다. 키 이름과 기본값은 구현하면서 바뀔 수 있고, 바뀌면 이 문서를 먼저 고친다. 기본값 중 "실측 후 결정"은 M2의 시연 결과로 정한다.

## 지금 받는 키 (M3 6부까지)

모르는 키는 오류이므로, **아직 구현되지 않은 절을 적으면 설정 전체가 거절된다.** 아래 표가 현재 버전이 받는 전부다. 뒤의 전체 초안은 앞으로의 모양이고, 마일스톤이 구현될 때마다 이 표로 옮겨 온다. 설정 파일은 `treadmill config check`로 확인한다.

| 키 | 형식 | 기본값 | 뜻과 규칙 |
|---|---|---|---|
| `version` | 정수 | 필수 | `1`만 받는다 |
| `campaign.name` | 문자열 | 필수 | 소문자, 숫자, 하이픈. 글자나 숫자로 시작. 63바이트 이하 |
| `campaign.mission_file` | 문자열 | `.treadmill/MISSION.md` | 레포 루트 기준 상대 경로. `..`와 절대 경로는 오류 |
| `campaign.base_branch` | 문자열 | `main` | 공백, 제어 문자, `-`로 시작하는 이름은 오류 |
| `budget.iteration.*` | 아래 참조 | 한도 없음 | 이터레이션 하나의 한도 |
| `budget.phase.<단계>.*` | 아래 참조 | 한도 없음 | 단계 이름은 `plan`, `build`, `experiment`, `feedback` |
| `budget.daily.*` | 아래 참조 | 한도 없음 | 지난 24시간의 한도. 닿으면 풀릴 때까지 대기 |
| `budget.total.*` | 아래 참조 | 한도 없음 | 캠페인 누적 한도. 닿으면 일시정지 |
| `loop.max_phase_attempts` | 정수 | `3` | 1 이상. 첫 시작을 포함한 단계 시도 상한. 엔진이 죽어 이어받을 때마다 하나씩 쓴다 |
| `loop.max_agent_attempts` | 정수 | `4` | 1 이상. 한 단계 안에서 에이전트를 부르는 횟수의 상한. PLAN은 계획이 받아들여질 때까지, BUILD는 게이트가 통과할 때까지 다시 부른다. 한도 응답으로 끝난 호출은 세지 않는다 |
| `loop.lanes` | 정수 | `1` | 1에서 16. 동시에 열어 둘 이터레이션 수. 사람의 결정을 기다리는 변경도 하나를 쥔다. 이터레이션을 시작할 때마다 base의 값을 다시 읽는다. 둘 이상이면 시간을 재는 지표는 옆 레인의 영향을 받는다 |
| `loop.breaker_threshold` | 정수 | `3` | 연속 실패 이터레이션 수. `0`이면 차단기를 끈다 |
| `loop.backoff_initial` | 시간 | `"1m"` | 실패 뒤 첫 대기. `"0s"`이면 백오프를 끈다 |
| `loop.backoff_max` | 시간 | `"1h"` | 대기의 최대값. `backoff_initial`보다 짧으면 오류 |
| `loop.no_progress.unchanged_tree` | 정수 | `2` | 변경 없는 시도의 연속 횟수. `0`이면 이 규칙을 끈다 |
| `loop.no_progress.same_failure` | 정수 | `3` | 같은 실패 지문의 연속 횟수. `0`이면 이 규칙을 끈다 |
| `loop.no_progress.oscillation` | 참거짓 | `true` | 이미 본 트리로 돌아가면 중단 |
| `gate[].name` | 문자열 | 필수 | 소문자, 숫자, 하이픈, 밑줄. 중복 불가. 출력 파일 이름이 된다 |
| `gate[].run` | 문자열 | 필수 | `/bin/sh -c`로 실행할 명령. 종료 코드 0이 통과 |
| `gate[].stage` | `build` 또는 `experiment` | `build` | `build`는 시도마다와 실험 단계에서, `experiment`는 실험 단계에서만 |
| `gate[].required` | 참거짓 | `true` | 거짓이면 결과만 기록하고 판정에 쓰지 않는다 |
| `gate[].timeout` | 시간 | `"10m"` | 0보다 커야 한다 |
| `gate[].idle_timeout` | 시간 | 없음 | 출력이 이만큼 없으면 멈춘 것으로 보고 끝낸다 |
| `gate[].retries` | 정수 | `0` | 0에서 5. 재시도로 통과하면 "불안정"으로 기록 |
| `gate[].parallel` | 참거짓 | `false` | 이웃한 `parallel` 게이트끼리 동시에 실행 |
| `gate[].max_output` | 크기 | `"256MiB"` | 출력이 이만큼 쌓이면 끝낸다 |
| `sandbox.kind` | `none`, `bwrap` | `"none"` | `bwrap`이면 게이트와 실험을 bubblewrap 안에서 돌린다: 읽기 전용 파일 시스템, 빈 홈 디렉터리, 보이지 않는 상태 디렉터리, 비워진 다른 사용자의 홈과 붙인 디스크, 따로 쓰는 프로세스 번호. 쓸 수 있는 곳은 작업 트리와 실험의 결과 디렉터리뿐이다. 에이전트도 가둔다: 에이전트 프로그램과, 내장 에이전트가 모델의 요청으로 돌리는 프로그램. `podman`은 아직 받지 않는다 |
| `sandbox.network` | `deny`, `allowlist`, `host` | `"deny"` | `kind = "bwrap"`일 때만 적을 수 있다. `deny`는 자기만의 루프백뿐, `allowlist`는 `sandbox.allow`의 호스트만(엔진의 프록시를 거쳐), `host`는 제한 없음. 게이트, 실험, 내장 에이전트가 돌리는 프로그램이 따른다 |
| `sandbox.allow` | 호스트 목록 | 없음 | `network = "allowlist"`일 때만, 그리고 그때는 반드시. `"crates.io"`(그 이름만), `"*.crates.io"`(그 아래의 모든 이름, 그 이름 자체는 아님), 뒤에 `:포트`. 포트를 적지 않으면 443과 80이다. 이름 자리에 주소도 된다(`"127.0.0.1:11434"`, `"[::1]:8080"`) |
| `executor.<이름>.allow` | 호스트 목록 | 없음 | 이 실행기의 `network = "allowlist"`일 때만, 그리고 그때는 반드시. 모양은 `sandbox.allow`와 같다. `sandbox.allow`가 더해지지 않는다 |
| `executor.<이름>.network` | `deny`, `allowlist`, `host` | 종류에 따라 | `sandbox.kind = "bwrap"`일 때만. 이 실행기의 프로그램이 닿는 네트워크. 적지 않으면 에이전트 프로그램(`command`)은 `host`(자기 서비스를 불러야 한다), 내장 에이전트(`openai-compat`)가 돌리는 프로그램은 `sandbox.network` |
| `executor.<이름>.read_only` | 경로 목록 | `[]` | `sandbox.kind = "bwrap"`일 때만. `sandbox.read_only`에 더해 이 실행기의 프로그램만 읽는 경로 |
| `executor.<이름>.writable` | 경로 목록 | `[]` | `sandbox.kind = "bwrap"`일 때만. 이 실행기의 프로그램이 쓰는 경로. 에이전트 프로그램이 로그인 정보와 설정을 두는 디렉터리를 여기에 적는다 |
| `sandbox.read_only` | 경로 목록 | `[]` | `kind = "bwrap"`일 때만. 가려지는 곳에 있어도 읽게 해 줄 경로(예: `~/.cargo`, `~/.rustup`, `/data/tools`). 가려지는 곳은 홈과 시스템의 것이 아닌 디렉터리다([08](08-security.md) 4.2절). `/`나 `~/`로 시작한다. 없는 경로는 빠진다 |
| `sandbox.writable` | 경로 목록 | `[]` | `kind = "bwrap"`일 때만. 작업 트리 말고도 쓰게 해 줄 경로(예: 빌드 캐시) |
| `sandbox.memory_max` | 크기 | 없음 | `kind = "bwrap"`일 때만. 가둔 명령 하나와 그것이 띄운 것 전부가 쓰는 메모리의 상한(예: `"4G"`). 넘으면 커널이 프로세스를 끝낸다. 스왑으로 밀지 않는다 |
| `sandbox.cpu_max` | 백분율 | 없음 | `kind = "bwrap"`일 때만. 프로세서 하나의 백분율로 적는 CPU 시간의 상한. `"200%"`가 둘이다. 1%부터 100000%까지 |
| `sandbox.tasks_max` | 정수 | 없음 | `kind = "bwrap"`일 때만. 한꺼번에 있을 수 있는 프로세스와 스레드의 수 |
| `sandbox.env_allow` | 문자열 목록 | `[]` | 게이트에 추가로 넘길 환경 변수 이름 |
| `executor.<이름>.kind` | 문자열 | 필수(프리셋이 주면 생략) | `"command"`는 에이전트 프로그램을 띄운다. `"openai-compat"`은 엔진의 내장 에이전트가 모델 서버에 직접 묻는다(M5 4부). 한 종류의 키를 다른 종류에 적으면 오류다 |
| `executor.<이름>.preset` | 문자열 | 없음 | 에이전트 프로그램은 `claude-code`, `codex`. 모델 서버는 `ollama`, `llama-cpp`, `vllm`(종류와 그 서버의 기본 주소를 준다. `model`은 적어야 한다). 아래 키 중 적지 않은 것을 프리셋이 채운다 |
| `executor.<이름>.argv` | 문자열 목록 | `command`에서 필수(프리셋이 주면 생략) | 프로그램과 인자. 셸을 거치지 않는다. `{prompt_file}`, `{last_message_file}` 자리표시자 |
| `executor.<이름>.prompt_via` | `stdin`, `arg`, `file` | `stdin` | 프롬프트 전달 방식. `{prompt_file}`은 `file`에서만 쓸 수 있다 |
| `executor.<이름>.usage_parser` | `none`, `claude-json`, `codex-jsonl` | `none` | 출력에서 사용량을 읽는 방식 |
| `executor.<이름>.env_allow` | 문자열 목록 | `[]` | 에이전트에 추가로 넘길 환경 변수 **이름**. `openai-compat`에서는 모델이 `run`으로 띄운 프로그램에 넘긴다. 이때 `api_key_env`의 변수는 적을 수 없다. 값을 적으면 오류이고, 오류 문구는 그 값을 다시 찍지 않는다 |
| `executor.<이름>.timeout` | 시간 | `"45m"` | 호출 하나의 최대 실행 시간. 예산에 남은 시간이 더 짧으면 그쪽이 적용된다 |
| `executor.<이름>.max_concurrent` | 정수 | 없음. `openai-compat`은 `1` | 1에서 64. 레인이 여럿일 때 이 실행기를 동시에 부를 수 있는 횟수. 없으면 레인 수가 한도다. 자리가 없는 레인은 자리가 날 때까지 기다리고, 그 시간은 호출의 시간에 들지 않는다 |
| `executor.<이름>.idle_timeout` | 시간 | 없음. `openai-compat`은 `"10m"` | 출력이 이만큼 없으면 멈춘 것으로 보고 끝낸다. 프리셋은 `"15m"`. `openai-compat`에서는 서버가 이만큼 한 바이트도 보내지 않으면 그 질문을 끝내고 다시 묻는다. `stream = false`면 답이 다 될 때까지 조용한 것이 정상이라 적용하지 않는다 |
| `executor.<이름>.max_output` | 크기 | `"256MiB"` | 출력이 이만큼 쌓이면 끝낸다 |
| `executor.<이름>.limit_patterns` | 문자열 목록 | `[]` | 실패한 호출의 끝에 이 문구가 있으면 실패가 아니라 한도로 본다. 20개 이하, 각 200바이트 이하. 빈 문구는 오류 |
| `executor.<이름>.base_url` | 문자열 | `openai-compat`에서 필수 | 서버 주소. `/chat/completions` 앞까지다. 예: `http://127.0.0.1:11434/v1`. `https://`이거나 이 기계(`127.0.0.1`, `localhost`, `[::1]`)의 `http://`여야 한다. 사용자나 비밀번호가 든 주소는 오류다 |
| `executor.<이름>.model` | 문자열 | `openai-compat`에서 필수 | 서버가 아는 모델 이름 |
| `executor.<이름>.api_key_env` | 문자열 | 없음 | 키가 든 환경 변수의 **이름**. 적었는데 변수가 없으면 호출을 시작하지 않는다. 키 자체를 적으면 오류이고 문구는 그 값을 다시 찍지 않는다 |
| `executor.<이름>.allow_plain_http` | 참거짓 | `false` | 다른 기계의 `http://` 주소를 받는다. 프롬프트, 코드, 키가 평문으로 지나간다 |
| `executor.<이름>.instructions` | `short`, `detailed` | `short` | 모델에게 일하는 방법을 얼마나 풀어 말할지. `detailed`는 순서를 한 줄씩 적는다. 길을 잃는 작은 모델에 써 본다 |
| `executor.<이름>.context_window` | 정수 | 없음 | 서버에 올린 모델의 컨텍스트 크기(토큰). 1024 이상. 서버가 센 토큰이 이 크기의 70%에 닿으면 오래된 도구 출력을 대화에서 뺀다. 질문이 이 크기에 닿으면 그 답을 버리고 더 빼서 다시 묻고, 뺄 것이 없으면 호출을 끝낸다. 넘치는 대화를 말없이 잘라 내는 서버(Ollama)에서는 이것이 유일한 방어라, 없으면 `doctor`가 경고한다 |
| `executor.<이름>.max_turns` | 정수 | `60` | 호출 하나에서 모델이 답하는 횟수의 상한. 1에서 10000 |
| `executor.<이름>.max_tokens` | 정수 | `2000000` | 호출 하나에서 쓰는 새 토큰의 상한. 질문마다 대화 전체를 다시 보내므로, 서버가 캐시에서 읽었다고 알려 준 것(`cached_tokens`)은 빼고 센다. 알려 주지 않는 서버에서는 다시 보낸 것도 센다. 서버가 센 것만 센다 |
| `executor.<이름>.max_answer_tokens` | 정수 | 없음(서버의 기본) | 답 하나의 토큰 상한. 보이지 않는 생각도 여기에 든다. `context_window`보다 작아야 한다 |
| `executor.<이름>.temperature` | 실수 | 없음(서버의 기본) | 0에서 2 |
| `executor.<이름>.stream` | 참거짓 | `true` | 답을 스트림으로 받는다. 끄면 멈춘 서버를 호출의 시간이 다할 때에야 알아챈다 |
| `executor.<이름>.run_allow` | 문자열 목록 | `[]` | 모델이 `run` 도구로 띄울 수 있는 프로그램의 이름. 경로나 인자는 적지 않는다. 64개 이하. 비어 있으면 `run`을 모델에게 알려 주지 않는다. **샌드박스가 아니다**: 띄운 프로그램은 운영자의 권한으로 돈다 |
| `executor.<이름>.run_timeout` | 기간 | `"5m"` | 그렇게 띄운 프로그램 하나의 최대 시간. 호출에 남은 시간이 더 짧으면 그만큼이다. 모델에게도 알려 준다 |
| `phase.<단계>.executor` | 문자열 | 실행기가 하나면 그것 | 단계 이름은 `plan`, `build`, `feedback`. 실행기가 둘 이상이면 세 단계 모두 필수 |
| `forge.kind` | `local` 또는 `github` | `"local"` | `local`은 포지 없이 git만으로 돈다. `github`은 변경을 풀 리퀘스트로 연다([05](05-git-forge-merge.md) 6.2절). 아래 네 키는 `github`에서만 쓸 수 있고 `local`과 함께 적으면 오류다 |
| `forge.repo` | 문자열 | 원격 주소에서 얻음 | `"owner/name"`. 적지 않으면 캠페인을 붙인 레포의 주소(`https://github.com/owner/name.git`, `git@github.com:owner/name.git`)에서 읽는다. 주소가 그런 모양이 아니면 틱이 이 키를 적으라고 알린다 |
| `forge.token_env` | 문자열 | `"TREADMILL_FORGE_TOKEN"` | API 요청에 쓸 토큰이 든 환경 변수의 **이름**. 값을 적으면 오류이고, 오류 문구는 그 값을 다시 찍지 않는다. git의 fetch와 push는 이 키와 상관없이 `TREADMILL_FORGE_TOKEN`을 본다([05](05-git-forge-merge.md) 8.2절) |
| `forge.api_url` | 문자열 | `"https://api.github.com"` | GitHub Enterprise Server는 `"https://<호스트>/api/v3"`. `https`여야 한다. 사용자 정보, 질의, 공백이 든 주소는 오류다 |
| `forge.control_issue` | 정수 | 없음 | 캠페인을 쉬게 하는 이슈의 번호. 1 이상. 그 이슈에 `treadmill:stop` 라벨이 붙어 있는 동안 엔진은 이터레이션, 단계, 변경의 병합을 시작하지 않고, 라벨이 없어지면 스스로 이어 간다. 엔진은 그 이슈에 알림 글 하나를 두고 고쳐 쓴다. 이슈는 사람이 만든다. 읽지 못하는 이슈는 틱의 오류이고, 그동안 아무것도 시작되지 않는다([05](05-git-forge-merge.md) 7.1절) |
| `merge.mode` | `auto` 또는 `review` | `"review"` | `review`는 변경을 준비해 두고 사람을 기다린다. `auto`는 게이트와 정책을 통과한 변경을 병합한다. 필수 게이트가 하나도 없으면 `auto`는 오류다. `dry-run`은 아직 받지 않는다 |
| `merge.max_changed_lines` | 정수 | `800` | base와 견주어 더하고 뺀 줄의 합이 이를 넘으면 사람에게 넘긴다. 그 이터레이션의 계획과 보고서는 세지 않는다. 줄을 셀 수 없는 바이너리는 파일 수로만 잡힌다 |
| `merge.max_changed_files` | 정수 | `40` | 바뀐 파일 수가 이를 넘으면 사람에게 넘긴다 |
| `merge.max_binary_bytes` | 정수 | `1048576` | 텍스트가 아닌 파일 하나의 최대 바이트 수. 이를 넘는 파일이 든 변경은 푸시하지 않고 이터레이션이 `file_refused`로 실패한다([08](08-security.md) 6.3절). `0`이면 텍스트가 아닌 파일은 크기와 상관없이 막는다. base에 이미 그렇게 있던 파일은 세지 않는다 |
| `merge.test_removal_limit` | 정수 | `0` | 지운 테스트 파일(경로로 판단) 수가 이를 넘으면 사람에게 넘긴다. `0`이면 하나만 지워도 넘긴다 |
| `merge.protected_paths` | 문자열 목록 | `[]` | 기본 보호 경로([05](05-git-forge-merge.md) 5.3절)에 **더할** 패턴. 기본 목록에서 빼는 방법은 없다. 100개 이하 |
| `merge.dependencies` | `allow`, `review`, `deny` | `"review"` | 의존성 파일(매니페스트, 잠금 파일, 패키지 저장소 설정, `vendor/` 같은 디렉터리)을 건드린 변경을 어떻게 할지. `review`는 사람에게 넘기고, `deny`는 닫고, `allow`는 다른 변경과 똑같이 판정한다. `deny`는 `review` 모드에서도 닫는다([05](05-git-forge-merge.md) 5.2절) |
| `merge.dependency_paths` | 문자열 목록 | `[]` | 기본 의존성 파일 목록에 **더할** 패턴. 문법은 `merge.protected_paths`와 같다. 기본 목록에서 빼는 방법은 없다. 100개 이하 |
| `merge.require_ci` | 참거짓 | `github`에서 `true`, `local`에서 `false` | `auto` 병합 전에 포지의 체크가 전부 통과하기를 기다린다. 체크가 하나도 없는 것은 통과가 아니다. 체크가 없는 레포에서는 `false`로 적는다. `local` 포지에는 체크가 없으므로 `true`는 오류다. `review` 모드에서는 쓰이지 않는다([05](05-git-forge-merge.md) 5.2절) |
| `merge.ci_timeout` | 시간 | `"1h"` | 체크를 기다리는 상한. 처음 본 때부터 센다. 넘기면 변경을 사람에게 넘긴다. 0보다 크고 7일 이하 |
| `merge.auto_revert` | 참거짓 | `true` | 엔진의 병합 뒤에 base가 게이트를 통과하지 못하면 엔진은 그 병합을 되돌리는 변경을 연다. `true`면 그 변경을 엔진이 병합하고, `false`면 열어 두고 사람을 기다린다([05](05-git-forge-merge.md) 5.5절). `review` 모드에서는 엔진이 병합하지 않으므로 쓰이지 않는다 |
| `ledger.mirror` | `none` 또는 `branch` | `"none"` | `branch`이면 저널의 사본을 레포의 브랜치에 둔다([02](02-ledger-and-resume.md) 9절). 이터레이션 사이에서만 쓴다. 쓰지 못하면 경고이고 일은 계속한다. 그 브랜치가 이 저널의 앞부분이 아니면 캠페인이 정지한다. 켜면 저널을 레포의 독자가 읽는다([08](08-security.md) 6.2절) |
| `ledger.mirror_branch` | 문자열 | `"treadmill/ledger"` | 사본을 둘 브랜치. `treadmill/` 아래의 이름이어야 하고, 이터레이션 브랜치(`treadmill/i…`)나 되돌리기 브랜치(`treadmill/revert-…`)의 이름일 수 없다. `mirror`가 `none`이어도 검사한다. 한 레포에서 캠페인 둘이 사본을 두면 서로 다른 이름을 준다 |

`[[experiment]]`와 `[[metric]]`의 키는 아래 전체 초안의 "M3 4부" 블록에 적힌 것이 지금 받는 전부다.

사양 표면은 `treadmill.toml`이 아니라 그 옆의 `.treadmill/surface.toml`에 적는다(M9 2부, 선택). 키는 `[[capability]]`의 `id`, `scenarios`, `experiment` 셋이고, `experiment`는 실험이 하나뿐이면 뺄 수 있다. 이 파일이 있을 때만 `[[metric]]`에 `surface.passing`을 쓸 수 있다. 뜻은 [07](07-experiments-and-oracle.md) 6.5절에 있다.

`merge`의 세 상한은 예산과 달리 `0`이 진짜 한도다. "이런 것은 하나도 보지 않고 들이지 않는다"는 뜻이고, "한도 없음"으로 읽을 사람이 없다. 상한을 넘은 변경은 실패가 아니다. 엔진은 변경을 열어 둔 채 사람의 결정을 기다린다([05](05-git-forge-merge.md) 5.2절).

실행기 이름은 게이트 이름과 같은 규칙을 따른다(소문자, 숫자, 하이픈, 밑줄, 63바이트 이하). 실행기가 하나도 없는 설정도 유효하다. 그 설정으로는 게이트만 돌릴 수 있다. `experiment` 단계는 에이전트를 부르지 않으므로 `phase.experiment`는 오류다. 프리셋을 쓰면서 같은 표에 키를 적으면 그 키가 프리셋의 값을 통째로 바꾼다. 목록도 합치지 않고 바꾼다. 최종 결과는 `treadmill config check`가 보여 준다. 실행기의 동작은 [06](06-executors.md) 2.1절에 있다.

예산 표(`budget.*`) 안의 키는 다음과 같다. 적지 않은 키는 한도가 없다.

| 키 | 형식 | 규칙 |
|---|---|---|
| `wall_clock` | 시간 | 차감된 실행 시간의 합([03](03-loop-control.md) 4.1절) |
| `cost_usd` | 숫자 | 달러. 백만분의 일 달러 단위로 반올림해 저장 |
| `tokens` | 정수 | 입력과 출력의 합 |
| `agent_runs` | 정수 | 에이전트 실행 횟수 |
| `iterations` | 정수 | `budget.daily`와 `budget.total`에서만 쓸 수 있다 |

**예산 한도의 `0`은 오류다.** 초안은 "0이면 한도 없음"이었지만 M1에서 바꿨다. `cost_usd = 0`은 "돈을 쓰지 마라"로도 "한도 없음"으로도 읽힌다. 어느 쪽으로 잘못 읽어도 비싸다. 한도를 두지 않으려면 키를 지운다. 오류 문구가 그렇게 안내한다. 반면 `loop` 절의 문턱값은 `0`이 "그 규칙을 끈다"이고, `config check`가 "no circuit breaker"처럼 읽은 결과를 그대로 보여 준다.

시간은 `ms`, `s`, `m`, `h`, `d` 단위를 붙인 문자열이고 `"1h30m"`처럼 이어 쓸 수 있다. 소수는 받지 않는다. 크기는 `B`, `K`, `M`, `G`, `KiB`, `MiB`, `GiB`(1024의 거듭제곱)와 `KB`, `MB`, `GB`(1000의 거듭제곱)를 붙인다.

오류는 처음 하나가 아니라 **찾은 것을 전부** 키 경로와 함께 보고한다. 형식 오류(TOML 문법, 모르는 키, 값의 종류)는 줄과 칸을 알려 준다.

## 전체 초안

```toml
version = 1

# ── 캠페인 ───────────────────────────────────────────── M1
[campaign]
name = "trpg-engine"                 # 상태 디렉터리 이름으로도 쓰임. [a-z0-9-]
mission_file = ".treadmill/MISSION.md"
base_branch = "main"
language = "ko"                      # 엔진이 쓰는 커밋·PR·보고서 틀과 에이전트 지시의 언어. M2

# ── 예산 ─────────────────────────────────────────────── M1
[budget.iteration]
wall_clock = "2h"                    # 실측 후 결정
cost_usd = 5.0                       # 실측 후 결정
# tokens = 2000000                   # 적지 않으면 한도 없음. 0은 오류
agent_runs = 12

[budget.phase.build]
wall_clock = "90m"
agent_runs = 8

[budget.daily]                       # 24시간 창. 닿으면 풀릴 때까지 대기
cost_usd = 30.0
iterations = 40

# [budget.total]                     # 캠페인 누적(선택). 닿으면 일시정지
# cost_usd = 500.0

# ── 루프 제어 ────────────────────────────────────────── M0, M1
[loop]
max_phase_attempts = 3               # 한 단계의 시도 상한. 첫 시작 포함
breaker_threshold = 3                # 연속 실패 시 정지
breaker_auto_reset = false           # M4
backoff_initial = "1m"
backoff_max = "1h"
item_max_attempts = 2                # 한 작업 항목의 이터레이션이 이만큼 실패하면 격리. 0이면 끔. M3 7부
kind_max_streak = 3                  # 아래 종류가 병합으로 이만큼 이어지면 물러섬. 0이면 끔. M3 7부
streak_kinds = ["docs", "refactor", "chore"]   # 연속 상한을 두는 종류. M3 7부
stall_after = 10                     # 병합이 이만큼 이어져도 래칫 지표가 하나도 나아지지 않으면 한 번 알림. 0이면 끔. M9 1부
lanes = 1                            # 동시에 열어 둘 이터레이션 수. 최대 16. 사람의 결정을 기다리는 변경도 레인 하나를 쥔다. M7 3부
backlog_min = 5                      # 이보다 적으면 발굴. 아직 없음
learnings_max_bytes = 16384          # .treadmill/LEARNINGS.md에서 프롬프트에 넣는 양(끝부분부터). 0이면 넣지 않음. 최대 262144. M3 8부
run_files_kept = 500                 # 상태 디렉터리의 runs/에 실행 파일(프롬프트, 출력, 보고)을 남겨 둘 최근 이터레이션 수. 0이면 모두 남김. 0이 아니면 16 이상. M4 6부

[loop.no_progress]
unchanged_tree = 2                   # 변경 없는 시도 연속 횟수
same_failure = 3                     # 같은 실패 지문 연속 횟수
oscillation = true                   # 이미 본 트리로 돌아가면 중단

# ── 실행기 ───────────────────────────────────────────── M2(command), M5(openai-compat)
[executor.cloud]
preset = "claude-code"               # 프리셋이 kind, argv, 사용량 추출기, 한도 문구를 제공
timeout = "45m"                      # 적은 키는 프리셋의 값을 바꾼다
idle_timeout = "10m"

[executor.local]
preset = "ollama"                    # kind와 기본 주소(http://127.0.0.1:11434/v1)를 준다
model = "…"
context_window = 32768
max_turns = 60
timeout = "60m"
idle_timeout = "10m"                 # 서버가 이만큼 조용하면 그 질문을 끝내고 다시 묻는다
run_allow = ["cargo"]                # 모델이 띄울 수 있는 프로그램. 비우면 아무것도 못 띄운다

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
idle_timeout = "5m"                  # 출력이 이만큼 없으면 종료
retries = 0
parallel = false                     # 이웃한 parallel 게이트끼리 동시에 실행
max_output = "256MiB"                # 출력이 이만큼 쌓이면 종료

# ── 실험과 지표 ──────────────────────────────────────── M3 4부
[[experiment]]                       # 20개까지
name = "playthrough"                 # 게이트 이름과 같은 규칙. gate, gates, flaky, tests, diff, surface는 못 쓴다
run = ".treadmill/oracle/playthrough.sh"
timeout = "30m"                      # 시행 하나의 제한 시간. 기본 10m
trials = 8                           # 1~100. 기본 1. 차례로 돈다
metrics_file = "metrics.json"        # 시행이 $TREADMILL_OUT 아래에 쓰는 파일. 기본값이 이것
max_output = "256MiB"                # 출력이 이만큼 쌓이면 종료

[[metric]]                           # 100개까지
name = "playthrough.completion_rate" # <실험 이름>.<지표 파일의 키>
direction = "up"                     # up | down. 필수
aggregate = "mean"                   # mean | median | min | max | p95. 기본 mean
ratchet = true                       # 병합될 자리의 커밋보다 나빠지면 닫는다. 기본 false
tolerance = 0.02                     # 래칫이 봐주는 폭(절대값). 기본 0. ratchet과 함께만
at_least = 0.5                       # 절대 하한. 없으면 키를 뺀다
# at_most = 250                      # 절대 상한

[[metric]]
name = "playthrough.turns"           # 셋 다 없으면 기록만 하고 판정에 끼지 않는다
direction = "down"
aggregate = "median"

# ── 포지 ─────────────────────────────────────────────── M2(local), M3 1부(github), M3 6부(control_issue)
[forge]
kind = "github"                      # local | github
repo = "owner/name"                  # 적지 않으면 원격 주소에서 얻는다
token_env = "TREADMILL_FORGE_TOKEN"  # 값이 아니라 환경 변수 이름
api_url = "https://api.github.com"   # GitHub Enterprise Server는 https://<호스트>/api/v3
control_issue = 1                    # 정지 라벨을 보는 이슈(선택). M3 6부. 상태 보고는 M4

# ── 머지 ─────────────────────────────────────────────── M2, M3
[merge]
mode = "review"                      # auto | review | dry-run
method = "squash"
require_ci = true                    # M3 1부. github에서 기본 true
ci_timeout = "1h"                    # M3 1부
max_changed_lines = 800
max_changed_files = 40
max_binary_bytes = 1048576           # M6 5부. 텍스트가 아닌 파일 하나의 최대 크기
dependencies = "review"              # M3 3부. allow | review | deny
dependency_paths = []                # M3 3부. 기본 의존성 파일 목록에 더할 것
auto_revert = true                   # M3 2부. 깨진 병합의 되돌리기를 엔진이 병합할지
branch_prefix = "treadmill/"
failed_branch_retention = "7d"
protected_paths = []                 # 기본 보호 경로에 더할 것
test_removal_limit = 0               # 지우거나 끈 테스트 수가 이를 넘으면 사람에게

# ── 샌드박스 ─────────────────────────────────────────── M1(kind = "none", env_allow), M6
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

# 데드맨의 기한은 설정이 아니라 `treadmill watchdog`의 옵션이다
# (--no-progress, --max-wait). 이유는 04의 6절.

# 알림의 웹훅 주소도 설정이 아니다. 엔진이 도는 기계의 환경 변수
# TREADMILL_WEBHOOK_URL이다. 주소가 곧 비밀이라 레포에 두지 않는다(04의 6.1절).

# ── 원장 ─────────────────────────────────────────────── M3 5부(mirror)
[ledger]
mirror = "branch"                    # none | branch. 기본 none
mirror_branch = "treadmill/ledger"   # treadmill/ 아래. 기본값이 이것
# segment_max = "16MiB"              # 아직 받지 않는 키다. 세그먼트는 16MiB에서 넘어간다
```

## 검증 규칙

설정을 읽을 때 다음을 검사하고, 어기면 실행하지 않는다.

- 모르는 키는 오류다. 오타가 조용히 무시되지 않게 한다. (M1)
- `merge.mode = "auto"`인데 필수 게이트가 없으면 오류다. (M2) `review`에서 필수 게이트가 없으면 `doctor`가 경고한다.
- `merge.mode = "auto"`이고 `sandbox.kind = "none"`이면 오류다. `i_understand_the_risk = true`로만 풀 수 있다. (만들지 않았다. `doctor`의 경고로 둔다. 이유는 [11](11-milestones.md)의 M6 2부.)
- `sandbox.network`, `sandbox.read_only`, `sandbox.writable`은 `sandbox.kind = "bwrap"`일 때만 적을 수 있다. 가두지 않는 설정에 적으면 오류다. 실행기의 `network`, `read_only`, `writable`도, 상한 셋(`memory_max`, `cpu_max`, `tasks_max`)도 같다. (M6 1부, 2부, 3부)
- 상한 셋 가운데 하나라도 적으면 가둔 명령을 `systemd-run --user --scope` 안에서 띄운다. 사용자의 systemd와 cgroup v2가 있어야 하고, 없으면 틱이 곤란으로 끝난다. (M6 3부)
- 지표의 이름은 `<실험 이름>.<키>`이고 그 실험이 설정에 있어야 한다. 없으면 오류다. 실험이 그 키를 실제로 내놓는지는 설정만으로 알 수 없다. `treadmill experiment run`으로 미리 보고, 캠페인에서는 판정에 끼는 지표에 값이 없으면 변경을 닫는다. (M3 4부)
- `tolerance`는 `ratchet = true`와 함께만 쓴다. `at_least`가 `at_most`보다 크면 오류다. 실험과 지표의 이름은 겹칠 수 없다. (M3 4부)
- 초안의 `[[experiment]]` 키 `parallel`과 `seed`는 받지 않는다. 모르는 키 오류가 된다([07](07-experiments-and-oracle.md) 3.3절). 내장 지표(`tests.count` 등)도 아직 없다.
- 어느 지표도 읽지 않는 실험은 경고다. 캠페인이 돌리지 않는다. (M3 4부)
- 시간과 크기 값은 단위가 붙은 문자열이다. 단위 없는 숫자는 오류다. (M1)
- 예산 한도는 0보다 커야 한다. 한도가 없으면 키를 뺀다. (M1)
- 예산이 하나도 없으면 경고다. 시도 상한과 차단기만 지출을 묶게 된다. (M1)
- 실행기의 `timeout`이 단계 예산보다 크면 경고다.
- 시크릿 값이 설정 파일에 직접 들어 있는 것으로 보이면(토큰 형식 탐지) 오류다. 오류 문구에는 키 경로만 적고 값은 다시 찍지 않는다. 탐지는 널리 쓰이는 토큰의 머리말(`sk-`, `ghp_`, `github_pat_`, `glpat-`, `xoxb-`, `AKIA`, `AIza` 등)과 개인 키 블록을 본다. 모든 시크릿을 잡는다는 보장이 아니라 흔한 실수를 막는 장치다. (M1)

## 명령행에서 덮어쓰기

운영자는 일부 값을 명령행이나 환경 변수로 덮어쓸 수 있다. 덮어쓸 수 있는 것은 **더 안전한 방향**뿐이다. 예산을 줄이거나 병합 모드를 `review`나 `dry-run`으로 낮추는 것은 되고, 그 반대는 설정 파일의 변경(사람이 승인한 PR)으로만 한다.

## 상태 디렉터리 위치

우선순위 순이다.

1. `--state-dir` 옵션
2. `TREADMILL_STATE_DIR` 환경 변수
3. systemd가 준 `STATE_DIRECTORY` 아래의 `<캠페인 이름>`
4. `$XDG_STATE_HOME/treadmill/<캠페인 이름>`, 없으면 `~/.local/state/treadmill/<캠페인 이름>`

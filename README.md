# Treadmill

**한국어** | [English](README.en.md)

과제 한 문장을 받아 기획, 개발, 실험, 피드백을 끝없이 반복하는 범용 LLM 오케스트레이션 엔진입니다.

일은 LLM 에이전트가 하고, 엔진은 그 바깥에서 기록하고, 한도를 걸고, 판정하고, 병합합니다. 모든 변경은 브랜치, 커밋, PR, 병합으로 들어갑니다. 엔진은 언제 죽어도 원장을 읽고 하던 곳에서 이어받습니다. 로컬 LLM과 클라우드 에이전트를 같은 방식으로 붙입니다.

## 상태

**한 바퀴가 돕니다.** 캠페인을 레포에 붙이고 `treadmill tick`을 부르면 엔진이 기획, 개발, 실험, 피드백을 차례로 돌고, 게이트를 통과한 변경을 병합하거나 사람에게 넘깁니다. 어느 순간에 죽여도 다음 틱이 이어받습니다. 아직 0.1 전입니다. 포지는 한 기계 안에서 끝나는 `local`과, 변경을 풀 리퀘스트로 여는 `github` 둘입니다.

있는 것:

- M0 기반: 원장(해시 체인 저널), 상태 기계, 이어받기 결정, 기본 CLI
- M1 한도: 프로세스 그룹 감독, 게이트 실행과 판정, 예산, 무진전 탐지, 설정 파일 검증
- M2 로컬 완주: git 워크트리와 `local` 포지, 에이전트 CLI 실행기(Claude Code와 Codex 프리셋), 틱과 4단계 러너, 머지 정책 1차, 푸시 전 시크릿 검사, `tick`·`doctor`·`attach`·`stop` 명령
- M3 GitHub 1부: `github` 포지(PR 열기, 코멘트, 초안 해제, 병합, 닫기), 병합 전에 레포의 CI 체크 기다리기, GitHub의 요청 한도에 맞춰 기다리기, 토큰으로 받아 오고 푸시하기
- M3 GitHub 2부: 병합한 뒤에 base에 들어간 커밋을 검증하고, 게이트가 통과하지 못하면 그 병합을 되돌리는 PR을 열어 병합하기. 되돌릴 수 없으면 캠페인을 세우기
- M3 GitHub 3부: 의존성 파일(매니페스트, 잠금 파일, `vendor/` 등)을 건드린 변경을 사람에게 넘기거나 닫는 정책(`merge.dependencies`), 그 규칙을 에이전트에게 미리 알리기
- M3 GitHub 4부: 실험과 지표. 캠페인이 정한 명령으로 수치를 재고, 변경이 올라갈 커밋에서 잰 값보다 나빠졌거나 정해 둔 범위를 벗어난 변경은 병합하지 않기(래칫). 캠페인 밖에서 재 보는 `experiment run` 명령
- M3 GitHub 5부: 원장 미러. 켜면(`[ledger] mirror = "branch"`) 저널의 사본을 레포의 전용 브랜치에 두고, 기계를 잃었을 때 다른 기계에서 `ledger restore`로 캠페인을 이어받기. 두 기계가 같은 캠페인을 굴리면 알아채고 멈추기. 저널에 적기 전에 자격 증명 모양의 글 지우기
- M3 GitHub 6부: GitHub에서 캠페인 쉬게 하기. 설정에 적은 이슈(`[forge] control_issue`)에 `treadmill:stop` 라벨을 붙이면 엔진이 새 일을 시작하지 않고, 떼면 스스로 이어 가기. 엔진이 그 이슈에 지금 상태를 알리는 코멘트 두기. 사람에게 넘긴 PR에 `treadmill:needs-human` 라벨 달기
- M3 7부: 작업을 고르는 순서. 엔진이 base 브랜치의 백로그와 원장으로 순서를 정해 기획 에이전트에게 알리고 어긴 계획은 되돌리기(결함이 먼저, 사람이 올린 것이 다음, 그 안에서는 우선순위). 이터레이션이 두 번 실패한 항목은 제쳐 두고 다른 일을 하기(`treadmill backlog release`로 풀기). 문서·리팩터링·잡일이 세 번 이어 병합되면 다른 일에 차례 주기
- M3 8부: 교훈 파일. 돌아보는 에이전트가 `.treadmill/LEARNINGS.md`에 이 레포에서 배운 것을 적고, 그 뒤의 모든 프롬프트에 그 내용이 들어가기(길어지면 정한 크기까지 끝부분만). 기획 에이전트에게 지금의 지표 값 알리기
- M4 1부: 타이머로 굴리기. 일하는 틱이 `heartbeat.json`에 생존 신호를 남기고, `treadmill watchdog`이 너무 오래 조용한 캠페인을 종료 코드로 알리기. systemd 유닛과 타이머(시스템용, 사용자용)
- M4 2부: 상주하는 엔진 `treadmill run`. 틱과 쉬기를 되풀이하고, systemd에 준비됨·상태·살아 있음을 알리기(`Type=notify`). 기록이 오래 없으면 다시 띄워지게 하기(`--stall-limit`)
- M4 3부: 웹훅 알림. 엔진이 캠페인을 세우거나 변경을 사람에게 넘기거나 병합을 되돌리면 `TREADMILL_WEBHOOK_URL`로 알리기. `watchdog --notify`가 같은 문제를 간격을 늘려 다시 알리고 풀리면 알리기
- M4 4부: 보고. `treadmill history`(이터레이션마다 언제, 얼마나, 어떻게 끝났나, 왜 실패했나, 얼마 썼나)와 `treadmill report`(기간별 병합과 실패, 실패 이유, 비용, 걸린 시간의 분포). systemd 저널에서는 줄마다 로그 수준 붙이기
- M4 5부: 긴 캠페인. 엔진이 틱마다 저널을 처음부터 읽지 않고 상태 사본에서 이어 열기(기록 20만 개에서 0.9초가 0.09초로). 사본을 믿지 못하면 처음부터 재생하고, 하루에 한 번은 전체를 읽고, `ledger verify`가 사본을 저널과 견주기
- M5 로컬 모델: OpenAI 호환 서버를 직접 부르는 내장 에이전트
- M6 격리: 게이트, 실험, 에이전트를 bubblewrap으로 가두기, 닿는 호스트의 목록, 메모리와 CPU 상한
- M7 병렬: 여러 이터레이션을 레인으로 동시에 굴리고(`loop.lanes`) 병합은 한 줄로 세우기, 엔진 하나로 여러 캠페인 돌리기(`treadmill run --all`)

아직 없는 것:

- **실제 GitHub 레포에서 돌려 본 기록.** `github` 포지는 GitHub의 문서를 따라 만들었고 문서를 흉내 낸 대역 서버로 시험했습니다. 실제 레포에서의 첫 실행은 [CLI 안내](docs/guide/cli.md#github에서-돌리기)의 절차대로, 버려도 되는 레포에서 `review` 모드로 하세요.
- 24시간 운전을 돌린 기록. 운전 스크립트(`scripts/soak.sh`)와 판정 기준은 있고, 개발 중에는 12분씩 돌려 메모리와 열린 파일이 늘지 않는 것만 봤습니다. 엔진은 `tick`을 타이머로 부르거나 `run`으로 상주시키고, 사람이 봐야 할 일은 웹훅과 `watchdog`의 종료 코드로 알립니다. systemd 유닛과 타이머는 `packaging/systemd/`에 있습니다([타이머로 굴리기](docs/guide/cli.md#타이머로-굴리기)).
- 실제 로컬 모델로 오래 돌린 기록. 실제 모델로 열 바퀴를 돌려 [찾은 문제를 고쳤고](docs/plan/11-milestones.md), 그보다 긴 운전은 아직입니다. 모델 서버(Ollama, llama.cpp, vLLM 등 OpenAI 호환 API)를 직접 부르는 내장 에이전트(`kind = "openai-compat"`)를 붙이는 방법은 [CLI 안내](docs/guide/cli.md#로컬-모델로-돌리기)에 있습니다.
- 기본으로 켜진 샌드박스. 에이전트, 게이트, 실험을 bubblewrap으로 가둘 수 있지만(`[sandbox] kind = "bwrap"`, [CLI 안내](docs/guide/cli.md#게이트와-실험-가두기)) 켜야 켜집니다. **켜지 않으면 에이전트와 게이트는 운영자의 권한으로 돕니다.** 가둔 에이전트 프로그램도 기본으로는 네트워크에 닿고, 닿는 호스트를 목록으로 좁힐 수 있습니다(`network = "allowlist"`). 메모리, CPU, 태스크 수의 상한은 적어야 걸리고(`sandbox.memory_max` 등) 사용자의 systemd가 필요합니다. 푸시 전에는 시크릿과 함께 파일의 종류(프로그램, 큰 바이너리, 레포 밖을 가리키는 링크)를 보고, 포지에 올리는 글에서 자격 증명 모양의 줄을 지웁니다. 믿는 레포에서, 잃어도 되는 계정으로 돌리세요.
- 실제 에이전트 CLI로 한 시연. 개발 중에는 가짜 에이전트로만 돌렸습니다. 프리셋은 공식 문서로 확인한 것이고, 첫 실제 실행의 절차는 [CLI 안내](docs/guide/cli.md#실제-에이전트로-돌리기)에 있습니다.

진행 상황과 구현하며 정한 것은 [마일스톤](docs/plan/11-milestones.md)에 있습니다.

## 써 보기

Rust 1.89 이상, git 2.34 이상, Linux가 필요합니다. `github` 포지를 쓰려면 curl도 필요합니다.

```
cargo build --release
./target/release/treadmill --help
```

**루프가 도는 모습 보기.** `packaging/smoke.sh target/release/treadmill`이 가짜 에이전트로 한 바퀴를 돌려 보여 줍니다. 모델도 네트워크도 쓰지 않습니다. 손으로 하나씩 해 보려면 [tests/agents/README.md](tests/agents/README.md)의 "손으로 돌려 보기"를 그대로 따라 하면 됩니다. 끝나면 대상 레포의 `main`에 이터레이션마다 커밋이 하나씩 쌓여 있습니다.

**자기 레포에 붙이기.** 레포의 base 브랜치에 `treadmill.toml`과 `.treadmill/MISSION.md`를 넣은 뒤:

```
treadmill init --campaign demo --mission "과제 한 문장" --repo /path/to/repo.git
treadmill doctor --campaign demo          # 틱에 필요한 것이 갖춰졌는지
treadmill tick --campaign demo --max-iterations 1
treadmill status --campaign demo
```

기본 병합 모드는 `review`입니다. 엔진은 통과한 변경을 `treadmill/i000001` 브랜치로 준비해 두고 사람의 결정을 기다립니다. 엔진이 스스로 병합하게 하려면 설정에 `[merge] mode = "auto"`를 적습니다.

**게이트만 써 보기.** 저장소 루트의 [treadmill.toml](treadmill.toml)은 이 저장소 자신의 게이트(fmt, clippy, test, doc)를 담은 예시입니다.

```
./target/release/treadmill config check     # treadmill.toml 확인
./target/release/treadmill gate run         # 게이트를 엔진이 돌리는 방식 그대로 실행
./target/release/treadmill experiment run   # 실험을 돌려 지표를 보기(설정에 [[experiment]]가 있을 때)
```

## 문서

- [CLI 안내](docs/guide/cli.md): 지금 쓸 수 있는 명령, 사람에게 넘어온 변경을 정하는 법, GitHub에서 돌리기, 종료 코드, 원장에 문제가 생겼을 때
- [운영 안내](docs/ops/README.md): 서버에 올리기, 백업, 업그레이드, 문제가 생겼을 때
- [보안 안내](docs/security/README.md): 권하는 구성, 엔진이 지키는 것과 막지 못하는 것. 취약점은 [SECURITY.md](SECURITY.md)로
- [기여하기](CONTRIBUTING.md), [변경 기록](CHANGELOG.md)
- [가짜 에이전트](tests/agents/README.md): 토큰을 쓰지 않고 루프를 돌려 보는 스크립트 모음
- [계획서](docs/plan/README.md): 아키텍처, 원장과 이어받기, 루프 제어, 하트비트, 머지 정책, 보안, 테스트, 패키징, 마일스톤
- [첨삭](docs/review/2026-12-10-idea-and-deepseek-review.md): 원 아이디어와 선행 사례 검토

## 원칙

1. 캠페인만 무한하고 그 아래는 전부 유한합니다.
2. 엔진이 강제하고, 에이전트에게 부탁하지 않습니다.
3. 만드는 자와 판정하는 자를 분리합니다.
4. 기다림은 프로세스가 아니라 기록된 상태입니다.
5. 사람은 언제든 멈출 수 있습니다.

## 라이선스

[MIT](LICENSE-MIT) 또는 [Apache-2.0](LICENSE-APACHE) 중 골라 쓸 수 있습니다(`MIT OR Apache-2.0`).

따로 밝히지 않는 한, 이 저장소에 넣으려고 보낸 기여는 Apache-2.0 라이선스의 정의에 따라 추가 조건 없이 위와 같은 이중 라이선스로 제공됩니다.

# Treadmill

과제 한 문장을 받아 기획, 개발, 실험, 피드백을 끝없이 반복하는 범용 LLM 오케스트레이션 엔진입니다.

일은 LLM 에이전트가 하고, 엔진은 그 바깥에서 기록하고, 한도를 걸고, 판정하고, 병합합니다. 모든 변경은 브랜치, 커밋, PR, 병합으로 들어갑니다. 엔진은 언제 죽어도 원장을 읽고 하던 곳에서 이어받습니다. 로컬 LLM과 클라우드 에이전트를 같은 방식으로 붙입니다.

## 상태

**한 바퀴가 돕니다.** 캠페인을 레포에 붙이고 `treadmill tick`을 부르면 엔진이 기획, 개발, 실험, 피드백을 차례로 돌고, 게이트를 통과한 변경을 병합하거나 사람에게 넘깁니다. 어느 순간에 죽여도 다음 틱이 이어받습니다. 아직 0.1 전이고, 한 기계 안에서 끝나는 `local` 포지로만 돕니다.

있는 것:

- M0 기반: 원장(해시 체인 저널), 상태 기계, 이어받기 결정, 기본 CLI
- M1 한도: 프로세스 그룹 감독, 게이트 실행과 판정, 예산, 무진전 탐지, 설정 파일 검증
- M2 로컬 완주: git 워크트리와 `local` 포지, 에이전트 CLI 실행기(Claude Code와 Codex 프리셋), 틱과 4단계 러너, 머지 정책 1차, 푸시 전 시크릿 검사, `tick`·`doctor`·`attach`·`stop` 명령

아직 없는 것:

- GitHub의 PR과 CI 연동(M3). 지금의 "PR"은 상태 디렉터리의 기록이고, 병합은 base 브랜치로의 푸시입니다.
- 데몬과 systemd 유닛(M4). 지금은 `tick`을 cron이나 타이머로 부릅니다.
- 로컬 LLM을 직접 부르는 내장 에이전트(M5). 지금은 명령줄 에이전트만 붙습니다.
- 샌드박스(M6). **에이전트와 게이트는 운영자의 권한으로 돕니다.** 믿는 레포에서, 잃어도 되는 계정으로 돌리세요.
- 실제 에이전트 CLI로 한 시연. 개발 중에는 가짜 에이전트로만 돌렸습니다. 프리셋은 공식 문서로 확인한 것이고, 첫 실제 실행의 절차는 [CLI 안내](docs/guide/cli.md#실제-에이전트로-돌리기)에 있습니다.

진행 상황과 구현하며 정한 것은 [마일스톤](docs/plan/11-milestones.md)에 있습니다.

## 써 보기

Rust 1.89 이상, git 2.34 이상, Linux가 필요합니다.

```
cargo build --release
./target/release/treadmill --help
```

**루프가 도는 모습 보기.** 모델도 네트워크도 쓰지 않는 가짜 에이전트로 몇 초 안에 세 바퀴를 돌려 볼 수 있습니다. [tests/agents/README.md](tests/agents/README.md)의 "손으로 돌려 보기"를 그대로 따라 하면 됩니다. 끝나면 대상 레포의 `main`에 이터레이션마다 커밋이 하나씩 쌓여 있습니다.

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
```

## 문서

- [CLI 안내](docs/guide/cli.md): 지금 쓸 수 있는 명령, 사람에게 넘어온 변경을 정하는 법, 종료 코드, 원장에 문제가 생겼을 때
- [가짜 에이전트](tests/agents/README.md): 토큰을 쓰지 않고 루프를 돌려 보는 스크립트 모음
- [계획서](docs/plan/README.md): 아키텍처, 원장과 이어받기, 루프 제어, 하트비트, 머지 정책, 보안, 테스트, 패키징, 마일스톤
- [첨삭](docs/review/2026-12-10-idea-and-deepseek-review.md): 원 아이디어와 선행 사례 검토

## 원칙

1. 캠페인만 무한하고 그 아래는 전부 유한합니다.
2. 엔진이 강제하고, 에이전트에게 부탁하지 않습니다.
3. 만드는 자와 판정하는 자를 분리합니다.
4. 기다림은 프로세스가 아니라 기록된 상태입니다.
5. 사람은 언제든 멈출 수 있습니다.

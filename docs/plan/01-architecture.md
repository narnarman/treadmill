# 01. 아키텍처

## 1. 전체 그림

```
          사람                          포지 (GitHub 등)
            │ 임무, 정책, 정지             ▲   │ PR 상태, CI 결과
            ▼                             │   ▼
┌──────────────────────────────── treadmill ────────────────────────────────┐
│  CLI / 데몬                                                               │
│     │                                                                     │
│     ▼                                                                     │
│  엔진(틱 실행기) ──────────────┬──────────────┬──────────────┐            │
│     │ 결정 요청                │              │              │            │
│     ▼                          ▼              ▼              ▼            │
│  코어(순수)                 원장           프로세스 감독    Git / 포지     │
│  상태 투영, 전이 결정,      저널, 락,       타임아웃,       워크트리,      │
│  예산, 무진전, 정책         스냅샷          그룹 종료       브랜치, PR     │
│                                               │                           │
└───────────────────────────────────────────────┼───────────────────────────┘
                                                ▼
                                   샌드박스 안의 자식 프로세스
                                   에이전트 CLI, 게이트, 실험
                                                │
                                                ▼
                                   LLM (로컬 서버 또는 클라우드 API)
```

엔진은 얇은 지휘자다. 판단은 코어의 순수 함수가 하고, 엔진은 그 결정을 실행하고 결과를 원장에 적는다.

## 2. 층 구조

| 층 | 수명 | 한도 | 담당 |
|---|---|---|---|
| L0 캠페인 | 무한 | 없음(사람, 차단기만 세움) | 코어의 캠페인 상태 |
| L1 이터레이션 | 유한 | 이터레이션 예산 | 코어 전이 결정 |
| L2 단계와 시도 루프 | 유한 | 단계 예산, 시도 상한, 무진전 탐지 | 엔진의 단계 러너 |
| L3 프로세스 | 유한 | 타임아웃, 유휴 감시, 자원 상한 | 프로세스 감독 |

아래 층의 한도는 항상 위 층의 남은 예산 안으로 잘린다. 예를 들어 이터레이션 예산이 7분 남았으면 타임아웃 20분짜리 게이트도 7분으로 실행한다.

## 3. 크레이트 구조

Cargo 워크스페이스로 구성한다. 경계는 입출력의 종류로 나눈다.

| 크레이트 | 책임 | 입출력 | 도입 |
|---|---|---|---|
| `treadmill-core` | 도메인 타입, 이벤트, 상태 투영, 전이 결정, 예산, 무진전 탐지, 설정 해석과 검증, 머지 정책 판정, 지표 집계와 판정 | 없음(순수) | M0, M1, M3 |
| `treadmill-ledger` | 저널 추가와 재생, 해시 체인, 찢긴 꼬리 복구, 락, 원자적 파일 쓰기 | 파일 | M0 |
| `treadmill-proc` | 자식 프로세스 감독: 타임아웃, 유휴 감시, 출력 상한, 프로세스 그룹 종료, 샌드박스 래핑 | 프로세스 | M1 |
| `treadmill-git` | git CLI 래퍼: 엔진 전용 저장소, 워크트리, 브랜치, 커밋, 푸시, 병합, 스쿼시, 트리 해시, 차이 요약, 워크트리 없이 브랜치에 파일 두기 | 프로세스 | M2 |
| `treadmill-forge` | `Forge` 트레이트와 구현(`local`, `github`) | 파일과 프로세스(`local`), 네트워크(`github`) | M2, M3 |
| `treadmill-agent` | `Executor` 트레이트와 구현(`command`, `openai-compat`), 프롬프트 렌더링 | 프로세스, 네트워크 | M2, M5 |
| `treadmill-engine` | 게이트 실행기, 실험 실행기, 틱 실행, 단계 러너, 스텝 대사, 원장 미러와 복원, 하트비트, 알림 | 위 전부 조합 | M1(게이트 실행기), M2, M3(실험 실행기), M4 |
| `treadmill-failpoint` | 이름 붙은 실패 지점. 테스트가 지정한 곳에서 프로세스를 죽인다. 릴리즈 빌드에서는 빈 함수다 | 없음 | M2 |
| `treadmill-cli` | 바이너리 `treadmill`. 인자 해석과 출력. 원장 파일과 엔진을 잇는다 | 터미널 | M0 |

의존 방향은 한쪽으로만 흐른다.

```
cli → engine → { core, ledger, proc, git, forge, agent }
git   → proc             git 명령도 감독기를 거쳐 실행한다
forge → git, ledger      local 포지가 git으로 병합하고, 기록 파일을 원자적으로 쓴다
forge → proc             github 포지가 HTTP 요청마다 curl을 감독기로 실행한다 (M3)
agent → core, proc       설정이 정한 대로(core) 에이전트 프로그램을 감독기로 실행한다(proc)
core와 ledger는 워크스페이스의 다른 크레이트에 의존하지 않는다.
failpoint는 아무것에도 의존하지 않고, 어느 크레이트나 쓸 수 있다.
```

`cli`는 `engine` 말고도 `forge`, `git`, `failpoint`를 직접 쓴다. 틱에 넘길 실제 세계(git 저장소, `local`과 `github` 포지)를 조립하는 곳이 CLI이기 때문이다.

초안은 "그 외 크레이트는 서로 의존하지 않는다"였다. M2에서 위 세 줄을, M3에서 `forge → proc`을 허용했다. git 명령에 타임아웃과 프로세스 그룹 정리가 필요하고(`proc`), 포지 없이 병합하려면 git이 필요하며(`git`), 기록 파일은 원장이 쓰는 것과 같은 방식으로 써야 하기 때문이다(`ledger`의 원자적 파일 쓰기). `agent`는 실행기 설정(`ExecutorConfig`), 단계, 사용량, 지문 타입을 `core`에서 가져다 쓴다. 방향은 여전히 한쪽이고, 순환은 없다.

모든 명령이 물려받는 기본 환경 변수 목록(`BASE_ENVIRONMENT`)은 `proc`에 둔다. 게이트(`engine`)와 에이전트(`agent`)가 같은 목록을 쓰고, 둘 다 `proc`에 의존하기 때문이다.

`core`는 `std` 외에 직렬화 라이브러리(serde, serde_json, toml)와 해시(sha2)만 쓴다. 둘 다 입력만으로 결과가 정해지는 계산이다. 파일, 프로세스, 네트워크, 시계, 난수는 쓰지 않는다. 시각과 씨앗은 인자로 받는다. 그래야 결정론 시뮬레이션이 가능하다([09 테스트 전략](09-testing.md)).

설정 해석도 `core`에 둔다. `core`가 받는 것은 파일 경로가 아니라 **문자열**이다. 파일을 읽는 일은 CLI와 엔진이 한다. 그래서 검증 규칙 전체를 입출력 없이 테스트할 수 있고, 설정에서 정책(`Policy`)을 만드는 코드가 정책을 쓰는 코드 옆에 있다.

`ledger`는 `core`를 모른다. 저널은 `(종류 문자열, JSON 데이터)` 쌍을 내용에 상관없이 저장한다. 이벤트 타입과 저널 레코드 사이의 변환은 엔진과 CLI가 맡는다. 그래서 이벤트 종류가 늘어도 저널 코드는 바뀌지 않는다.

### 왜 이렇게 나누는가

- `core`가 순수하면 상태 기계 전체를 속성 테스트와 시뮬레이션으로 덮을 수 있다. 무한 루프 엔진의 버그는 대부분 전이 규칙에서 나온다.
- `ledger`, `proc`은 엔진과 무관하게 쓸모 있는 부품이다. 독립 크레이트로 두면 테스트가 작아진다.
- `forge`, `agent`는 트레이트 뒤에 숨긴다. 가짜 구현으로 엔진을 네트워크 없이 끝까지 돌릴 수 있다.

## 4. 핵심 타입 (요약)

```rust
// treadmill-core
pub enum Phase { Plan, Build, Experiment, Feedback }

pub enum Event {                      // 원장에 기록되는 것의 전부
    CampaignCreated { .. },
    CampaignPaused { reason }, CampaignResumed, CampaignHalted { reason },
    IterationStarted { iter, item },
    PhaseStarted { iter, phase, attempt },
    PhaseResumed { iter, phase, attempt, cause },
    PhaseFinished { iter, phase, outcome },
    PhaseSkipped { iter, phase, reason },
    StepIntent { key, .. }, StepDone { key, .. }, StepFailed { key, .. },
    BudgetCharged { .. },
    WaitSet { until, reason }, WaitCleared,
    IterationFinished { iter, outcome },
    BreakerTripped { .. }, BreakerReset,
    ..
}

pub struct CampaignState { .. }       // 이벤트를 차례로 적용한 결과
impl CampaignState {
    pub fn apply(&mut self, e: &Event) -> Result<(), InvalidTransition>;
}

pub enum Action {                     // 엔진이 다음에 할 일
    StartIteration, StartPhase(Phase), ResumePhase(Phase),
    Wait { until, reason }, Idle { reason }, ..
}
pub fn decide(state: &CampaignState, now: Timestamp, policy: &Policy) -> Action;
// 레인이 여럿일 때(M7 2부): 열린 이터레이션마다 하나씩, 빈 레인이 있으면 시작 하나 더.
// decide는 이 목록의 첫째다.
pub fn decide_all(state: &CampaignState, now: Timestamp, policy: &Policy) -> Vec<Action>;
```

```rust
// treadmill-agent (M2 2부에서 확정)
pub trait Executor: Send + Sync {
    fn name(&self) -> &str;
    fn run(&self, req: &AgentRequest<'_>, cancel: &Cancel) -> Result<AgentOutcome, AgentError>;
}

// treadmill-forge (M2 1부에서 확정)
pub trait Forge {
    fn kind(&self) -> &'static str;
    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError>;       // 탐침
    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError>;
    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError>;
    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError>;
    fn merge(&self, id: &ChangeId, req: &MergeRequest) -> Result<MergeResult, ForgeError>;
    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError>;
    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError>;
    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError>;                       // 사람 몫 표시 (M3 6부)
    fn control_signals(&self) -> Result<ControlSignals, ForgeError>;               // 정지 라벨 등
    fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError>;    // 제어 이슈의 알림 글 (M3 6부)
}
```

```rust
// treadmill-engine (M2 3부에서 확정). 틱이 세계를 만지는 통로 전부다.
pub struct World<'a> {
    pub host: &'a dyn Host,            // 시계, 환경 변수, 상태 디렉터리의 파일, 운영자의 요청
    pub ledger: &'a mut dyn Ledger,    // 상태 읽기와 이벤트 기록
    pub workspace: &'a dyn Workspace,  // 저장소: 워크트리, 스냅숏, 커밋, 푸시
    pub runner: &'a dyn Runner,        // 게이트, 실험, 에이전트 실행
    pub forges: &'a dyn Forges,        // 설정이 가리키는 포지를 고른다 (M3)
    pub mirror: &'a dyn JournalMirror, // 저널의 사본을 원격에서 보고, 쓴다 (M3 5부)
    pub cancel: &'a Cancel,            // 밖에서 세우면 지금 돌리는 것을 끝낸다
}
pub fn tick(world: World<'_>, options: &TickOptions) -> Result<TickReport, EngineError>;
```

엔진은 이 일곱 가지를 통해서만 밖을 본다. 사본의 통로(`JournalMirror`)는 둘뿐이다. 보기(`look`)와 쓰기(`publish`)이고, 답은 "따라오고 있다(몇 번 레코드까지)"와 "이 저널의 사본이 아니다" 둘이다. 저널 파일을 읽는 일이 원장 통로가 아니라 여기에 있는 까닭은, 원장 통로는 이벤트와 상태만 알고 파일을 모르게 두려는 것이다([02](02-ledger-and-resume.md) 9절). 포지는 하나를 받지 않고 고르는 통로(`Forges::select`)를 받는다. 포지 종류가 설정(`[forge] kind`)에 있고, 설정은 이터레이션마다 대상 레포에서 다시 읽기 때문이다. 실제 구현은 `engine::world`(git, 시스템 시계, 자식 프로세스)와 CLI(원장 파일)에 있고, 시뮬레이션은 전부 메모리 안의 가짜로 바꾼다([09](09-testing.md) 4절). `Workspace`의 함수는 브랜치 이름이 아니라 **이터레이션 번호**를 받는다. 이름을 짓는 곳이 한 군데여야 엔진이 남의 브랜치를 건드릴 길이 없다.

초안과 달라진 점은 넷이다.

1. **동기 트레이트다.** 초안은 `async`였다. M2의 구현은 둘 다 자식 프로세스를 감독기로 돌리는 일이고 감독기는 동기다(8절). 지금 비동기로 감싸면 런타임 의존만 생긴다. 네트워크 입출력이 처음 들어온 M3(`github` 포지)에서 다시 판단했고, 동기로 남겼다. HTTP 요청도 자식 프로세스(curl)로 보내기 때문이다(9절).
2. **병합은 기대하는 커밋을 받는다.** `MergeRequest`에 게이트가 통과한 head 커밋(`expected_head`)과 병합 커밋 메시지가 들어간다. 포지는 그 커밋을 병합하거나 아무것도 병합하지 않는다. 병합 방식 인자는 뺐다. 방식은 squash 하나다([05](05-git-forge-merge.md) 5.4절).
3. **엔진이 대응할 수 있는 거절은 오류가 아니라 값이다.** `MergeResult`는 `Merged`, `HeadMoved`, `Behind`, `NotMergeable` 넷이다. 오류(`ForgeError`)는 포지 자체나 포지까지의 길에 문제가 있을 때만 쓴다. 오류 뒤에는 병합됐는지 알 수 없으므로 탐침(`find_change`)으로 확인한다.
4. **실행기도 같은 구분을 쓴다.** 프로그램이 시작된 뒤의 일은 전부 값(`AgentOutcome`)이다. 타임아웃, 유휴, 실패, 요금제 한도, 취소가 모두 `status`의 한 값이고 사용량이 함께 온다. 오류(`AgentError`)는 호출을 아예 하지 못했을 때만 쓴다. 요청이 말이 안 되거나, 기록 파일을 쓸 수 없거나, 프로그램을 시작할 수 없을 때다. 이때는 시도를 쓰지 않은 것이고, 무언가를 고치지 않고 다시 불러도 소용이 없다. 계약 전체는 [06](06-executors.md) 1절에 있다.

## 5. 한 이터레이션의 데이터 흐름

```
[PLAN]
  엔진: 백로그와 최근 결과를 모아 프롬프트 렌더링
  실행기: 에이전트가 계획 파일 작성 (plan.md, plan.json)
  엔진: 계획 구조 검증(작업 항목, 수용 기준, 예상 변경 범위)
[BUILD]
  엔진: 워크트리와 브랜치 준비
  반복(유한):
    실행기: 에이전트가 워크트리에서 작업
    엔진: 빠른 게이트 실행 → 실패 요약을 다음 시도 프롬프트에 넣음
    엔진: 무진전·예산 확인
  엔진: 커밋, 푸시, PR 생성(초안)
[EXPERIMENT]
  엔진: 전체 게이트 실행. 통과하면 실험 명령을 돌려 지표 수집
  엔진: 변경이 올라갈 커밋에서 잰 값과 비교해 판정(verdict) 기록
[FEEDBACK]
  엔진: 머지 정책 평가 → 병합, 사람 호출, 또는 닫기
  실행기: 에이전트가 보고서와 백로그·교훈 갱신안 작성
  엔진: 병합 후 base 검증, 뒷정리
```

에이전트가 엔진에 결과를 전달하는 통로는 **파일**뿐이다. 엔진은 에이전트의 채팅 출력을 판정에 쓰지 않는다.

## 6. 대상 레포 배치

엔진이 관리하는 레포(작업 대상)에는 다음이 놓인다.

```
treadmill.toml                 # 캠페인 설정. 보호 경로.
.treadmill/
  MISSION.md                   # 임무와 제약. 사람 소유. 보호 경로.
  LEARNINGS.md                 # 누적 교훈. 에이전트가 PR로 갱신.
  backlog/
    0012-dice-roller.md        # 작업 항목 하나당 파일 하나(병렬 충돌 최소화)
  iterations/
    000007-dice-roller/
      plan.md  plan.json       # 기획 산출물
      report.md                # 피드백 산출물
  prompts/                     # 프롬프트 재정의(선택). 보호 경로.
  oracle/                      # 판정에 쓰는 스크립트와 기준 데이터. 보호 경로.
```

이터레이션 문서는 그 이터레이션의 PR에 함께 들어간다. 그래서 병합 이력만 봐도 무엇을 왜 했는지 읽을 수 있다.

## 7. 상태 디렉터리 배치

원장과 실행 중 산출물은 작업 트리 밖에 둔다. 기본 위치는 `$XDG_STATE_HOME/treadmill/<캠페인 ID>/`이고, 시스템 서비스로 돌릴 때는 `/var/lib/treadmill/<캠페인>/`이다.

```
ledger/
  journal-00000000000000000001.jsonl   # 세그먼트. 이름은 첫 순번.
  state.json                           # 상태 투영. 저널에서 나온 사본. 엔진이 이어서 열 때도 쓴다([02](02-ledger-and-resume.md) 5.1절).
  torn-00000000000000000042.bin        # 잘라 낸 미완성 기록의 보관본(있을 때만)
lock                                   # 실행 락(flock 대상)
heartbeat.json                         # 생존 신호. 일하는 틱이 쓴다. 원장의 일부가 아니다
control/request.json                   # 일하는 엔진에게 남긴 일시정지, 정지 요청
runs/i000007/
  plan/  build/  feedback/             # 에이전트 호출마다 <단계>.<시도>.prompt.md, .stdout, .stderr
  build/check.2/                       # 시도별 게이트 출력
  experiment/                          # 게이트 출력과 gates.json
  experiment/metrics-<커밋>/            # 그 커밋에서 돌린 실험의 시행별 출력과 experiments.json
  summary.json                         # 이터레이션 한 줄 요약. 다음 기획의 프롬프트에 들어간다
  report.md                            # 엔진이 쓴 이터레이션 보고
metrics/<커밋>.json                    # 그 커밋에서 잰 지표. 같은 방법으로 잰 것이면 다시 재지 않는다
repo/                                  # 엔진 전용 bare 저장소. 원격 origin이 대상 레포를 가리킨다.
worktrees/i000007/                     # git 워크트리. repo/에 매달린다.
forge/changes/                         # local 포지의 기록(변경 하나에 파일 하나)
scratch/                               # git 출력, 커밋 메시지, HTTP 요청 본문과 응답의 임시 파일
```

기계를 잃었을 때 되살릴 수 있는 것은 이 가운데 `ledger/`의 저널뿐이고, 그것도 `[ledger] mirror = "branch"`를 켠 캠페인에서다([02](02-ledger-and-resume.md) 9.4절). `repo/`는 원격에서 다시 받고, 나머지는 없이 시작한다.

`runs/` 아래의 파일은 전부 파생물이다. 엔진의 판단은 원장에만 기대고, 이 파일이 없어져도 캠페인은 계속 간다. 그래서 오래된 이터레이션의 것은 지운다(`loop.run_files_kept`, 기본은 최근 500개).

엔진은 사용자의 체크아웃에 워크트리를 매달지 않는다. 상태 디렉터리에 자기 저장소를 따로 두고 거기서 fetch, 커밋, 푸시를 한다. 사용자의 작업 트리, 인덱스, 훅, 로컬 설정과 섞이지 않고, 엔진이 죽어도 사용자의 저장소에 반쯤 만든 워크트리 등록이 남지 않는다([05](05-git-forge-merge.md) 2절).

상태 디렉터리는 로컬 파일 시스템이어야 한다. NFS에서는 `flock`과 `fsync`의 보장이 약하다.

## 8. 동시성 모델

- 지금까지는 비동기 런타임이 없다. `git`, `forge`(`local`, `github`), `agent`(명령형)는 모두 자식 프로세스를 감독기로 돌리는 동기 코드다. 포지 API도 요청마다 curl을 돌린다(9절). 초안은 M3부터 `tokio`를 쓴다고 했지만, 포지 요청은 한 번에 하나씩 차례로 가므로 런타임이 해 줄 일이 없었다. LLM 응답을 흘려 받는 API 실행기(M5)에서 다시 판단한다.
- **프로세스 감독(`treadmill-proc`)은 런타임 없이 스레드로 구현한다.** 초안은 여기도 `tokio`였지만 M1에서 바꿨다. 이유는 셋이다.
  1. 감독의 정확성은 "리더의 종료를 알아챈다, 그룹을 죽인다, 리더를 거둔다"의 **순서**에 달려 있다([03](03-loop-control.md) 3.1절). 런타임의 자식 프로세스 처리는 종료를 알아채는 즉시 거두므로 그 사이에 끼어들 수 없다. `waitid(WNOWAIT)`를 직접 불러야 한다.
  2. 감독 하나에 필요한 것은 돕는 스레드 셋(종료 대기, 출력 두 줄기)과 감시를 맡는 호출 스레드다. 동시에 도는 자식은 설정으로 제한되는 소수이므로 스레드 비용은 문제가 아니다.
  3. 의존성이 줄어든다. `proc`은 `rustix`와 `thiserror`만 쓴다. 비동기 코드에서 부를 때는 블로킹 작업으로 감싼다.
- **원장 기록자는 언제나 하나다.** 레인이 여럿이면 단계마다 스레드가 하나씩 돈다. 상태를 읽고, 기록하고, 레포와 포지를 만지는 것은 **자리(floor)** 를 쥔 스레드 하나뿐이다. 자리는 뮤텍스 하나이고, 오래 걸리면서 자기 워크트리만 만지는 세 가지(에이전트 호출, 게이트, 실험)를 하는 동안만 놓는다. 초안은 기록을 맡은 태스크에 채널로 이벤트를 보내는 것이었다. 그러면 결정한 때의 상태와 기록되는 때의 상태가 달라질 수 있어 바꿨다(M7 3부).
- **한 캠페인에 엔진 프로세스는 하나다.** 실행 락으로 보장한다.
- 병렬이 들어가는 곳은 세 군데다.
  1. 단계 안 부채꼴 실행: 독립적인 게이트와 실험 시행을 동시에 돌린다. 이웃한 `parallel` 게이트는 한 묶음으로 동시에 돈다(M1). 실험의 시행은 차례로 돈다([07](07-experiments-and-oracle.md) 3.3절). 동시 실행 수의 상한은 아직 없다.
  2. 레인(M7 3부, `loop.lanes`): 서로 다른 작업 항목을 각자 워크트리에서 동시에 진행한다. 계획 단계와 피드백 단계(병합)는 한 번에 한 레인만 한다. 병합을 기다리는 줄은 [05](05-git-forge-merge.md) 5.6절에 있다.
  3. 다중 캠페인(M7 5부, `treadmill run --all`): 한 데몬이 여러 레포의 캠페인을 돌린다. 캠페인마다 스레드 하나이고, 캠페인끼리는 상태를 공유하지 않는다. 프로세스의 환경은 나눠 쓴다.
- 원 아이디어의 "순차 접근"은 **레인 안의 규칙**으로 지킨다. 한 레인의 단계는 절대 겹치지 않는다.

## 9. 기술 선택

| 항목 | 선택 | 이유 |
|---|---|---|
| 언어, 에디션 | Rust 2024 | 사용자 지정. 단일 정적 바이너리, 동시성 안전. |
| 비동기 런타임 | 아직 없음. API 실행기(M5)에서 판단 | 지금의 입출력은 전부 감독기가 돌리는 자식 프로세스다(8절). |
| 시스템 호출 | rustix | `waitid`, 프로세스 그룹 신호, `poll`을 `unsafe` 없이 쓴다. 워크스페이스는 `unsafe_code = forbid`다. |
| 시그널 | signal-hook | 핸들러에서 원자 플래그만 세운다. 나머지는 평범한 코드가 플래그를 읽는다. |
| git 연동 | `git` CLI 호출 | 워크트리와 인증 동작이 사용자의 git과 같다. 라이브러리 바인딩의 빌드 의존을 피한다. 최소 git 버전은 2.34다([05](05-git-forge-merge.md) 8절). |
| HTTP | 시스템의 `curl` 호출 | 아래 9.1절. |
| 직렬화 | serde, serde_json, toml | 저널은 JSONL, 설정은 TOML. |
| CLI | clap | 자동 완성과 man 페이지 생성. |
| 로그 | 표준 오류의 줄 | 저널의 스트림일 때 줄마다 수준을 붙인다. 구조화된 기록은 원장이고, 기계가 읽는 출력은 명령의 `--json`이다. `tracing`은 들이지 않았다([11](11-milestones.md)의 M4 4부). |
| 해시 | SHA-256 | 변조·손상 탐지 용도. 널리 검증됐고 도구 호환이 좋다. |
| 테스트 | 표준 테스트, proptest | 속성 테스트로 저널과 상태 기계를 검증. |

의존성은 적게 유지한다. 새 의존성은 라이선스와 유지 상태를 `cargo-deny`로 검사한 뒤 추가한다.

### 9.1 HTTP를 curl로 보내는 이유 (M3에서 결정)

초안은 `reqwest`와 `rustls`였다. M3에서 포지 요청을 실제로 만들면서 시스템의 `curl`을 git과 같은 방식으로, 감독기 아래의 자식 프로세스로 돌리기로 바꿨다.

- **TLS와 프록시가 그 기계의 것과 같다.** RHEL 계열은 시스템 전체 암호 정책(`update-crypto-policies`)과 CA 묶음을 OS가 관리한다. 시스템 curl은 그것을 그대로 따른다. 사내 프록시와 사설 CA도 운영자가 이미 curl에 맞춰 둔 설정이 그대로 통한다. 바이너리에 TLS 구현을 따로 넣으면 그 정책 밖에서 도는 암호 코드가 하나 더 생긴다.
- **의존성이 늘지 않는다.** 새 크레이트가 하나도 없다. `rustls` 계열을 넣으면 의존성 정책(저장소 루트의 `deny.toml`)이 허용하는 라이선스 목록(MIT, Apache-2.0, Unicode-3.0)을 ISC, BSD 계열로 넓혀야 하고, 암호 구현의 보안 권고를 우리 릴리스가 따라가야 한다.
- **취소와 타임아웃이 이미 있다.** 감독기는 자식을 프로세스 그룹째 끝내고 거둔다. 엔진을 멈추면 가는 중이던 요청도 git 명령과 같은 길로 끝난다.
- **요청 수가 적다.** 이터레이션 하나에 포지 요청은 수십 개고 차례로 간다. 요청마다 프로세스를 띄우고 연결을 새로 맺는 비용은 분 단위로 도는 이터레이션에서 보이지 않는다.

치르는 값도 있다. 실행 환경에 `curl`이 있어야 한다(RPM의 `Requires`에 넣는다). 연결을 재사용하지 않는다. 응답을 흘려 받는 일에는 맞지 않으므로 API 실행기(M5)는 따로 판단한다.

요청을 curl에 넘기는 방법과 토큰을 다루는 방법은 [08](08-security.md) 5절에, 전송 계층의 계약은 [05](05-git-forge-merge.md) 6절에 있다. 전송은 `Transport` 트레이트 뒤에 있어서, 나중에 다른 구현으로 바꿔도 포지 코드는 그대로다.

## 10. 확장 지점

| 지점 | 방법 | 예 |
|---|---|---|
| 실행기 | `Executor` 구현 또는 명령 템플릿 설정 | 새 에이전트 CLI |
| 포지 | `Forge` 구현 | GitLab, Forgejo |
| 샌드박스 | 프로세스 래퍼 설정 | bubblewrap, podman |
| 알림 | 웹훅 | 메신저, 이슈 코멘트 |
| 게이트, 실험 | 설정의 명령 | 어떤 언어·도구든 |

1.0 전에는 플러그인 ABI를 약속하지 않는다. 확장은 설정과 트레이트 구현(소스 수준)으로 한다.

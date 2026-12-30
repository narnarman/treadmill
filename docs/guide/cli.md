# CLI 안내 (M3 6부 기준)

지금 쓸 수 있는 명령과 그 약속을 정리한다. 캠페인을 레포에 붙이고 `tick`을 부르면 엔진이 기획, 개발, 실험, 피드백을 한 바퀴씩 돌고, 통과한 변경을 병합하거나 사람에게 넘긴다. 포지는 둘이다. 한 기계 안에서 끝나는 `local`(기본값)과, 변경을 풀 리퀘스트로 여는 `github`이다([GitHub에서 돌리기](#github에서-돌리기)). 데몬과 systemd 유닛은 M4에서 들어온다.

| 명령 | 하는 일 | 필요한 것 |
|---|---|---|
| `init`, `attach` | 캠페인 만들기, 일할 레포 정하기 | 캠페인(상태 디렉터리) |
| `doctor` | 틱에 필요한 것이 갖춰졌는지 점검 | 캠페인 |
| `tick` | 엔진을 한 번 깨워 캠페인이 쉴 때까지 일하게 하기 | 캠페인, 레포 |
| `run` | 상주하며 틱과 쉬기를 되풀이하기 | 캠페인, 레포 |
| `status` | 어디까지 왔는지 읽기 | 캠페인 |
| `pause`, `stop`, `resume` | 멈추기, 돌던 것까지 끝내며 멈추기, 풀기 | 캠페인 |
| `watchdog` | 캠페인이 너무 오래 조용한지 보고 종료 코드로 알리기 | 캠페인(읽기만) |
| `backlog release` | 거듭 실패해 제쳐 둔 작업 항목을 다시 고를 수 있게 하기 | 캠페인 |
| `ledger verify`, `ledger accept-loss` | 원장 검사와 유실 받아들이기 | 캠페인 |
| `ledger restore` | 레포에 둔 저널의 사본에서 캠페인 되살리기 | 빈 상태 디렉터리, 레포 |
| `config check` | 설정 파일 확인 | 설정 파일 |
| `gate list`, `gate run` | 게이트 목록과 실행 | 설정 파일 |
| `experiment run` | 실험을 돌려 지표 보기 | 설정 파일 |
| `completions` | 셸의 자동 완성 스크립트 출력하기 | 없음 |

`config`, `gate`, `experiment` 명령은 캠페인이 없어도 된다. 원장을 읽지도 쓰지도 않는다.

처음이라면 [가짜 에이전트로 돌려 보기](../../tests/agents/README.md)부터 하면 된다. 모델도 네트워크도 쓰지 않고 몇 초 안에 루프가 도는 모습을 볼 수 있다.

## 빌드

```
cargo build --release
./target/release/treadmill --help
```

Rust 1.89 이상이 필요하다. Linux에서만 시험했다.

### 다른 기계로 옮길 묶음 만들기

`packaging/build.sh`는 시스템의 라이브러리가 필요 없는 정적 바이너리를 만들어, man 페이지, 자동 완성, systemd 유닛, 들어간 크레이트들의 라이선스와 함께 `dist/`에 묶는다. 옮긴 기계에는 git이 있어야 하고, `github` 포지나 로컬 모델을 쓰려면 curl도 있어야 한다.

```
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
packaging/build.sh --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl
packaging/smoke.sh <푼 묶음>/treadmill      # 가짜 에이전트로 한 바퀴. 모델도 네트워크도 쓰지 않는다
```

같은 커밋과 같은 툴체인이면 어느 디렉터리에서 만들어도 같은 파일이 나온다. 아직 내려받을 수 있는 릴리즈는 없다.

### RPM과 DEB

`packaging/packages.sh`가 `dist/`의 묶음마다 RPM과 DEB를 하나씩 만든다(`rpmbuild`와 `dpkg-deb`가 필요하다). 바이너리가 정적이라 RPM 하나를 RHEL 8~10과 호환 배포판, Fedora에서 같이 쓴다.

```
packaging/packages.sh
sudo dnf install ./dist/treadmill-<버전>-1.x86_64.rpm      # RHEL 계열, Fedora
sudo apt install ./dist/treadmill_<버전>-1_amd64.deb       # Debian, Ubuntu
```

- 설치하면 사용자 `treadmill`, `/var/lib/treadmill`, `/etc/treadmill`이 생긴다. 서비스는 켜지 않는다([서버에서](#서버에서-시스템-서비스)의 캠페인 만들기부터 하면 된다).
- 업그레이드는 돌고 있는 엔진을 다시 띄우지 않는다. 에이전트가 하던 일을 버리지 않으려는 것이다. 타이머로 돌리면 다음 틱부터 새 버전이고, 상주시켰으면 편한 때에 `systemctl restart treadmill-run@<이름>`을 한다.
- 제거하면 유닛을 멈추고 끈다. `/var/lib/treadmill`의 캠페인은 남는다.
- 패키지 자체의 서명(GPG)은 아직 없다. 받은 파일은 아래 방법으로 확인한다.

### 받은 파일 확인하기

릴리즈의 파일은 GitHub Actions가 만들고, 어느 저장소의 어느 커밋에서 어느 워크플로가 만들었는지를 서명해 남긴다. 파일이 온전한지는 `SHA256SUMS`로, 어디에서 왔는지는 [GitHub CLI](https://cli.github.com/)로 확인한다.

```
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify treadmill-<버전>-1.x86_64.rpm --repo narnarman/treadmill
```

`*.cdx.json`은 바이너리에 들어간 크레이트의 목록(SBOM, CycloneDX 1.6)이다.

### 컨테이너로

`packaging/Containerfile`은 엔진과 git, curl, bubblewrap만 든 이미지를 만든다. 에이전트의 CLI와 게이트가 쓰는 도구는 들어 있지 않으니, 이것을 `FROM`으로 삼아 자기 이미지를 만든다. 캠페인은 `/var/lib/treadmill` 볼륨에 남는다. 컨테이너 안에서는 대개 사용자 네임스페이스를 만들 수 없어 `[sandbox] kind = "bwrap"`이 돌지 않는다. `treadmill doctor`가 알려 준다. 게시한 이미지는 없다.

```
packaging/build.sh && packaging/packages.sh
docker build --file packaging/Containerfile --tag treadmill dist
```

### 손으로 설치하기

묶음을 푼 디렉터리에서 손으로 설치하려면 이렇게 한다.

```
install -m 0755 treadmill /usr/bin/treadmill
install -d /usr/share/man/man1 && install -m 0644 man/*.1.gz /usr/share/man/man1/
install -D -m 0644 completions/treadmill.bash /usr/share/bash-completion/completions/treadmill
install -D -m 0644 completions/_treadmill /usr/share/zsh/site-functions/_treadmill
install -D -m 0644 completions/treadmill.fish /usr/share/fish/vendor_completions.d/treadmill.fish
```

자동 완성만 필요하면 `treadmill completions bash`(또는 `zsh`, `fish`)의 출력을 그 셸이 읽는 자리에 둔다.

## 캠페인 위치

캠페인 하나는 상태 디렉터리 하나다. 위치는 아래 순서로 정한다.

1. `--state-dir <DIR>` 옵션
2. `TREADMILL_STATE_DIR` 환경 변수
3. systemd가 준 `STATE_DIRECTORY`(여러 개면 첫째) 아래의 `<캠페인 이름>`
4. `$XDG_STATE_HOME/treadmill/<캠페인 이름>`
5. `~/.local/state/treadmill/<캠페인 이름>`

3번부터는 캠페인 이름이 필요하다. `--campaign <NAME>`이나 `TREADMILL_CAMPAIGN`으로 준다. 이름은 소문자, 숫자, 하이픈으로 1자에서 63자이고 문자나 숫자로 시작한다. 두 옵션은 하위 명령 앞뒤 어디에 써도 된다.

상태 디렉터리는 로컬 파일 시스템에 둔다. NFS에서는 잠금과 `fsync`의 보장이 약하다.

1번과 2번에 상대 경로를 주면 명령을 내린 디렉터리를 기준으로 읽는다. 엔진은 그 자리에서 절대 경로로 바꿔 쓴다.

```
<상태 디렉터리>/
  lock                                  실행 락. 지우지 않는다.
  ledger/
    journal-00000000000000000001.jsonl  저널 세그먼트. 이름은 첫 기록의 순번.
    state.json                          상태 사본. 저널에서 다시 만들 수 있다. 엔진이 이어서 열 때도 쓴다.
    torn-<순번>.bin                     잘라 낸 미완성 기록의 보관본(있을 때만).
  heartbeat.json                        일하는 엔진의 생존 신호. 원장의 일부가 아니다.
  watchdog.json                         감시가 웹훅으로 무엇을 언제 알렸는지(`--notify`일 때만).
  control/request.json                  일하는 엔진에게 남긴 멈춤 요청(있을 때만).
  repo/                                 엔진의 저장소. 대상 레포에서 받아 오고 그리로 푸시한다.
  worktrees/i000007/                    이터레이션 7의 작업 트리. 끝나면 지운다.
  runs/i000007/                         이터레이션 7의 실행 기록. 아래 참조.
  forge/changes/                        `local` 포지의 변경 기록. 변경 하나에 파일 하나.
  forge/holds/                          사람이 보류한 변경의 표시.
  scratch/                              임시 파일.
```

엔진은 대상 레포의 디렉터리에서 일하지 않는다. `repo/`에 자기 저장소를 두고, 이터레이션마다 `worktrees/` 아래에 작업 트리를 만든다. 대상 레포에 닿는 것은 받아 오기와 `treadmill/`로 시작하는 브랜치의 푸시, 그리고 병합(base 브랜치로의 푸시)뿐이다.

이터레이션의 실행 기록은 이렇게 남는다. 에이전트가 무엇을 받았고 무엇을 했는지는 여기서 본다. `runs/`는 소유자만 들어갈 수 있는 디렉터리(0700)이고, 그 안의 파일은 0600이다.

```
runs/i000007/
  plan/plan.1.prompt.md                 계획 에이전트의 1번째 호출이 받은 프롬프트
  plan/plan.1.stdout, plan.1.stderr     그 호출의 출력
  build/build.1.prompt.md, ...          빌더의 호출. 다시 부르면 build.2, build.3
  build/build.1.earlier-1.stdout, ...   엔진이 죽어 끊긴 호출의 것. 같은 번호로 다시 부르기 전에 옮겨 둔다
  build/check.1/                        1번째 호출 뒤에 돈 게이트의 출력. gates.json에 종료 코드까지 전체
  experiment/gates.json                 실험 단계의 게이트 결과 전체
  experiment/<게이트>.<시도>.stdout     게이트별 출력
  feedback/feedback.1.prompt.md, ...    보고 에이전트의 호출
  report.md                             이터레이션 보고서(엔진이 쓴 요약)
  summary.json                          결과 한 줄 요약
```

## 명령

### init

```
treadmill init --campaign demo --mission "로컬 LLM으로 TRPG 엔진 만들기"
treadmill init --campaign demo --mission "..." --repo /srv/git/game.git --base main
```

캠페인을 만든다. 저널의 첫 기록 `campaign.created`가 된다. 캠페인은 한 번만 만들 수 있다. 이미 있으면 종료 코드 6으로 거절하고 아무것도 바꾸지 않는다.

`--repo`를 주면 만들면서 레포에 붙인다(`attach`와 같다). 레포를 잘못 적었으면 캠페인을 만들기 전에 거절하므로 반쯤 만들어진 캠페인이 남지 않는다.

`--mission`과 `pause --reason`처럼 사람이 친 글은 저널에 적힌다. 그 안에 토큰 모양의 글이 있으면 그 글은 통째로 "지웠다"는 문구로 바뀌어 적힌다([저널의 사본](#저널의-사본과-다른-기계에서-이어받기)).

### attach

```
treadmill attach --campaign demo --repo /srv/git/game.git
treadmill attach --campaign demo --repo https://example.com/team/game.git --base develop
```

캠페인이 일할 레포와 base 브랜치를 정한다. 레포는 URL이거나 저장소가 있는 디렉터리다. 디렉터리는 절대 경로로 바꿔 기록한다. base의 기본값은 `main`이다.

- 엔진은 base 브랜치의 `treadmill.toml`을 읽는다. 에이전트가 브랜치에서 고친 설정은 병합되기 전까지 효력이 없다.
- **주소에 자격 증명을 넣지 않는다.** `https://이름:암호@host/…`나 `https://토큰@host/…` 같은 주소는 종료 코드 2로 거절한다. 주소는 저널과 엔진의 git 설정에 그대로 적히기 때문이다. `https` 원격의 토큰은 환경 변수 `TREADMILL_FORGE_TOKEN`에 둔다. `ssh://git@host/…`와 `git@host:…`는 된다. `init --repo`와 `ledger restore --repo`도 같다.
- 다시 `attach`하면 캠페인이 옮겨 간다. 레포가 이사했을 때 쓴다. 같은 값으로 다시 부르면 아무것도 기록하지 않는다.
- 이터레이션이 열려 있는 동안에는 종료 코드 6으로 거절한다. 하던 일의 브랜치가 옛 레포에 있기 때문이다.
- 레포가 이 기계의 디렉터리이고 bare가 아니면, base 브랜치를 체크아웃해 둔 상태에서는 병합(그 브랜치로의 푸시)을 git이 거절한다. `doctor`가 미리 알려 준다. bare 저장소를 쓰거나 다른 브랜치를 체크아웃해 둔다.

### doctor

```
treadmill doctor --campaign demo
treadmill doctor --campaign demo --json
```

틱이 돌 수 있는지 점검한다. 원장에 아무것도 쓰지 않는다. 엔진의 저장소로 받아 오기는 한다.

```
ok    campaign    demo, active, 0 iterations finished
ok    git         version 2.43.0
ok    repository  /tmp/demo/remote.git, branch main at 6b83b761ff39
ok    config      treadmill.toml on that commit
ok    executor    agent: /bin/sh
ok    gates       1 gate, 1 required
warn  merge       mode review: every change waits for a person, and the next iteration waits with it. Set [merge] mode = "auto" to let the engine merge
a tick can run; look at the 1 warning
```

| 점검 | 보는 것 |
|---|---|
| `campaign` | 캠페인의 이름, 상태, 끝난 이터레이션 수 |
| `request` | 읽히지 않은 멈춤 요청이 남아 있는지 |
| `git` | git이 있고 2.34 이상인지 |
| `repository` | 레포에 닿는지, base 브랜치가 있는지, 병합이 거절될 원격은 아닌지 |
| `config` | base 브랜치의 `treadmill.toml`을 읽을 수 있고 규칙에 맞는지 |
| `executor` | 실행기마다 그 프로그램이 `PATH`에 있고 실행할 수 있는지. `openai-compat` 실행기는 모델 서버가 답하는지, 키를 받는지, 모델 목록에 그 모델이 있는지([로컬 모델로 돌리기](#로컬-모델로-돌리기)) |
| `sandbox` | 가두기로 했으면 bubblewrap이 여기서 도는지, 무엇이 가둬지는지, 상한을 적었으면 그것이 걸리는지, 실행기마다 네트워크에 닿는지, `PATH`가 가려지는 디렉터리를 가리키는지. 가두지 않은 채 `auto`로 병합하면 경고([게이트와 실험 가두기](#게이트와-실험-가두기)) |
| `gates` | 필수 게이트가 있는지 |
| `merge` | 병합 모드가 무엇이고 그것이 무엇을 뜻하는지. 의존성 파일을 건드린 변경이 어떻게 되는지(`auto` 모드이거나 `deny`일 때 한 줄 더) |
| `forge` | 설정이 고른 포지를 여기서 쓸 수 있는지. `github`이면 curl이 있는지, 토큰 변수가 있는지, GitHub가 그 토큰을 받는지, 레포에 쓸 수 있는지, 레포가 squash 병합을 허용하는지 |
| `git access` | (`github`, https 원격) git이 받아 오고 푸시할 때 토큰을 내는지, 이 기계의 git 설정에 맡기는지 |
| `checks` | (`github`, `auto` 모드) 병합 전에 GitHub의 체크를 기다리는지, 얼마나 기다리는지 |
| `steering` | (`github`) 캠페인을 쉬게 하는 이슈(`forge.control_issue`)가 있는지, 읽히는지. 그 이슈에 정지 라벨이 붙어 있으면 경고다. 읽지 못하면 실패다. 틱이 아무것도 시작하지 못할 것이기 때문이다 |
| `mirror` | 저널의 사본을 두는지. 둔다면 그 브랜치가 저널의 몇 번 기록까지 갖고 있는지. 브랜치가 이 저널의 사본이 아니면 실패다. 다음 틱이 캠페인을 정지할 것이기 때문이다. 브랜치를 볼 수 없으면 경고다 |

실패한 점검이 하나라도 있으면 종료 코드 1이다. 경고만 있으면 0이다. 에이전트 CLI의 버전과 옵션이 프리셋과 맞는지는 아직 보지 않는다. 프로그램이 있는지까지만 본다.

### tick

```
treadmill tick --campaign demo
treadmill tick --campaign demo --time-limit 50m
treadmill tick --campaign demo --max-iterations 1 --json
```

엔진을 한 번 깨운다. 엔진은 원장이 말하는 다음 일을 집어 든다. 이터레이션을 시작하거나, 하던 단계를 이어 가거나, 죽은 엔진의 일을 이어받는다. 그리고 **캠페인이 쉬어야 할 때까지** 일한다. 틱 하나가 이터레이션 하나라는 뜻이 아니다. 제한을 주지 않으면 이터레이션을 몇 개든 이어서 돈다.

```
tick: 1 iteration finished, 61 records written
now:  waiting for a person to decide the change of iteration 1 (branch treadmill/i000001): merge it into the base branch, or delete the branch to turn it down
```

틱이 끝나는 경우와 종료 코드는 다음과 같다.

| 끝난 이유 | `--json`의 `end.end` | 종료 코드 |
|---|---|---|
| 캠페인이 일시정지돼 있다, 또는 요청을 받아 일시정지했다 | `idle`, `paused` | 0 |
| 캠페인이 기다린다(백오프, 하루 예산, 실행기나 포지의 사용 한도, 포지의 체크, 사람의 결정) | `waiting` | 0 |
| `--time-limit`이나 `--max-iterations`에 닿았다 | `time_limit`, `iteration_limit` | 0 |
| 신호를 받았다 | `interrupted` | 0 |
| 다른 틱이 일하는 중이라 아무것도 하지 않았다 | `busy` | 0 |
| 스텝이 바깥 사정으로 실패했고 나중에 다시 한다 | `waiting`, `trouble`에 사유 | 1 |
| 캠페인이 정지(halted)돼 있다 | `idle` | 4 |

- **타이머에 걸어 쓴다.** 5분마다 부르든 1분마다 부르든 같다. 앞의 틱이 아직 일하고 있으면 뒤의 틱은 아무것도 하지 않고 0으로 끝난다. 기다리는 캠페인의 틱은 기한을 확인하고 바로 끝난다. systemd 타이머와 cron의 예는 [타이머로 굴리기](#타이머로-굴리기)에 있다.
- **`--time-limit`은 새 스텝을 시작하지 않는 시각이다.** 돌고 있는 스텝을 자르지 않는다. 아무리 짧아도 틱마다 스텝 하나는 끝낸다. 준비(저장소 가져오기)만으로 시간이 다 되는 곳에서도 앞으로 나아가게 하려는 것이다. 에이전트 호출을 자르는 것은 실행기의 `timeout`과 예산이다.
- **`--max-iterations`는 이터레이션을 이만큼 끝내면 틱을 끝낸다.** 하나씩 보면서 돌리고 싶을 때 쓴다. 마지막 이터레이션이 부른 것은 적고 끝낸다. 변경이 사람을 기다리거나 실패 뒤에 쉬어야 하면 `waiting`으로, 차단기가 서면 정지로(종료 코드 4) 끝난다.
- **신호.** `SIGTERM`, `SIGINT`, `SIGHUP`을 받으면 돌던 에이전트나 게이트를 끝내고(먼저 `SIGTERM`, 10초 뒤 `SIGKILL`) 틱이 끝난다. 캠페인은 `active`로 남고 다음 틱이 그 스텝부터 이어 간다. 캠페인을 멈추려면 신호가 아니라 `pause`나 `stop`을 쓴다.
- **죽은 엔진.** 틱이 `SIGKILL`이나 전원 손실로 죽어도 다음 틱이 원장을 읽고 이어받는다. 같은 브랜치, 같은 변경, 같은 병합을 두 번 만들지 않는다. 같은 단계에서 거듭 죽으면 단계의 시도 상한(`loop.max_phase_attempts`)에 닿아 그 이터레이션이 실패로 끝난다.
- 레포에 붙지 않은 캠페인의 틱은 종료 코드 6이다. base 브랜치의 `treadmill.toml`을 쓸 수 없으면 2다.
- **경고.** 일을 막지 않는 문제는 표준 오류에 `treadmill: warning: …` 한 줄로, `--json`에서는 `warnings` 목록으로 나온다. 종료 코드를 바꾸지 않는다. 지금 경고는 하나다. 저널의 사본을 레포에 올리지 못한 경우다([저널의 사본](#저널의-사본과-다른-기계에서-이어받기)).

### run

```
treadmill run --campaign demo
treadmill run --campaign demo --poll 30s --stall-limit 3h
```

상주하는 엔진이다. 틱 하나를 돌리고, 쉬고, 다음 틱을 돌린다. `tick`을 타이머에 거는 것과 같은 일을 프로세스 하나가 한다. 둘 중 하나만 쓴다(둘을 함께 켜도 락 때문에 한쪽만 일하지만 얻는 것이 없다).

- **쉬는 길이.** `--poll`(기본 `1m`)이다. 캠페인이 그보다 가까운 시각을 기다리면(CI의 다음 확인 같은 것) 그 시각에 깬다.
- **틱 사이에는 락을 쥐지 않는다.** `pause`, `stop`, `resume`, `backlog release`가 그대로 듣는다. `stop`은 돌던 스텝을 끝내고 캠페인을 멈춘다. 엔진은 남아서 `resume`을 기다린다.
- **끝나는 경우.** `SIGTERM`, `SIGINT`, `SIGHUP`을 받으면 돌던 스텝을 끝내고 종료 코드 0으로 끝난다. 캠페인은 `active`로 남고 다음에 뜬 엔진이 그 스텝부터 잇는다. 원장이 손상됐으면 3, 캠페인이 없거나 레포에 붙지 않았으면 6으로 스스로 끝난다. 그 밖의 실패(설정을 읽지 못함, 원격에 닿지 않음, 정지된 캠페인)는 한 번 말하고 쉬었다가 다시 한다.
- **출력.** 틱마다 `tick`과 같은 두 줄을 내되, 직전 틱과 같은 말은 다시 적지 않는다. 기다리는 캠페인이 로그를 채우지 않는다.
- **`--max-iterations <N>`.** 이터레이션을 모두 이만큼 끝내면 0으로 끝난다. 시험 삼아 돌릴 때 쓴다.
- **systemd에 알리는 것.** `NOTIFY_SOCKET`이 있으면(`Type=notify` 유닛) 준비됐을 때 `READY=1`, 틱이 끝날 때마다 캠페인의 상태 한 줄(`systemctl status`에 보인다), 끝날 때 `STOPPING=1`을 보낸다. 유닛에 `WatchdogSec`이 있으면 그 절반마다 `WATCHDOG=1`을 보낸다.
- **`--stall-limit <DURATION>`.** 이만큼 기록이 없으면 `WATCHDOG=1`을 멈춘다. systemd가 엔진과 그 자식을 끝내고 다시 띄우며, 새 엔진이 원장에서 이어받는다. **가장 긴 스텝보다 길게 잡는다.** 에이전트 호출 하나가 도는 동안에는 기록이 늘지 않으므로, 짧게 잡으면 일하는 엔진을 거듭 죽인다. 주지 않으면 `WATCHDOG=1`은 프로세스가 살아 있다는 뜻일 뿐이다.

유닛 파일과 거는 방법은 [타이머로 굴리기](#타이머로-굴리기)의 "상주하는 엔진으로"에 있다.

#### 캠페인 여럿을 프로세스 하나로

```
treadmill run alpha beta
treadmill run --all
treadmill run --all --at-once 2 --turn 30m
```

이름을 늘어놓거나 `--all`을 준다. 캠페인마다 위의 루프가 하나씩, 동시에 돈다. 상태, 락, 레포, 예산은 캠페인마다 따로다. 하나를 `pause`하거나 `stop`해도 나머지는 그대로 돈다.

- **어느 캠페인인가.** 이름으로 찾는 상태 디렉터리에 있는 것이다. `--all`은 엔진이 뜰 때 거기 있는 캠페인 전부다. 나중에 만든 캠페인은 엔진을 다시 띄워야 들어온다. 이름과 `--campaign`, `--state-dir`(또는 그 환경 변수)을 함께 주면 거절한다.
- **`--at-once <N>`.** 동시에 일하는 캠페인을 이만큼으로 묶는다. 나머지는 차례를 기다리고, 가장 오래 기다린 캠페인이 다음이다. 할 일이 없어 쉬는 캠페인은 차례를 쥐지 않는다. 주지 않으면 모두 함께 일한다. 요금제의 한도나 GPU 하나를 나눠 쓸 때 준다.
- **`--turn <DURATION>`.** 차례 하나의 길이다(기본 `30m`). 시간이 다 되면 돌던 스텝을 끝내고 넘긴다. 자르지 않으므로 에이전트 호출 하나가 길면 그만큼 넘친다. 아무리 짧아도 스텝 하나는 끝낸다. `--at-once`가 있어야 쓴다.
- **레인과 함께.** `--at-once`는 캠페인을 센다. 캠페인 하나가 레인 셋이면 에이전트 셋이 돌 수 있다. 실행기의 `max_concurrent`도 캠페인 안에서만 센다.
- **`--max-iterations`** 는 캠페인마다의 수다.
- **출력.** 줄마다 앞에 캠페인의 이름이 붙는다(`alpha: tick: …`). `systemctl status`의 줄은 `alpha: … | beta: …`이다.
- **하나가 더 갈 수 없을 때.** 원장이 손상됐거나 레포에 붙지 않은 캠페인은 이유와 `this campaign is not kept going any more`를 적고 빠진다. 나머지는 계속 돈다. 고친 뒤에는 엔진을 다시 띄운다. 나머지가 모두 끝나면 처음 빠진 캠페인의 종료 코드로 끝난다. 신호를 받아 끝날 때는 0이다. 이름을 잘못 적은 것처럼 뜰 때 알 수 있는 잘못은 아무것도 돌리지 않고 거절한다.
- **`--stall-limit`.** 어느 한 캠페인이라도 일하는 중에 그만큼 기록이 없으면 `WATCHDOG=1`을 멈춘다. systemd는 프로세스 전체를 다시 띄우므로 나머지의 돌던 스텝도 함께 끊긴다. 차례를 기다리는 것은 세지 않는다.

**환경을 나눠 쓴다.** 포지 토큰, 웹훅 주소, `env_allow`가 가리키는 변수가 모든 캠페인에 같다. 캠페인 하나의 `treadmill.toml`이 다른 캠페인을 위해 둔 변수의 이름을 적으면 그 값이 자기 에이전트에게 간다. 그리고 엔진은 그 캠페인의 설정이 가리킨 시크릿만 알아보고 가린다. 서로의 시크릿을 알아도 되는 캠페인만 함께 돌린다. 그렇지 않으면 `treadmill-run@<이름>.service`를 하나씩 쓴다. 엔진의 결함(패닉)도 프로세스 하나를 통째로 끝낸다. 다시 뜨면 원장에서 이어받는다.

### status

```
treadmill status --campaign demo
treadmill status --campaign demo --json
```

읽기만 한다. 락을 오래 잡지 않고 파일을 고치지 않으므로 엔진이 도는 중에도 안전하다. 저널을 처음부터 재생해 상태를 만들고, 그 상태에서 엔진이 다음에 할 일(`next`)을 함께 보여 준다. 시작만 있고 끝이 없는 단계가 있으면 `take over build of iteration 1 (attempt 2)`처럼 이어받기 계획이 나온다.

```
campaign    demo
mission     작은 작업을 하나씩 계속 더한다.
repository  /tmp/demo/remote.git, branch main
status      active
engine      not running
created     2026-12-11T05:05:01.398589Z
last event  2026-12-11T05:05:02.139253Z
ledger      63 records in 1 segment, head 63:b4f2eb9a3f7f
waiting     for a person to decide the change of iteration 1 (branch treadmill/i000001)
iteration   none open; the next is 2
budget      last 24 hours: 1 of 12 iterations, 3 of 60 agent runs
finished    1 iteration: 0 merged, 0 rejected, 0 abandoned, 1 escalated
breaker     0 failed iterations in a row
next        look whether a person has decided the change that is waiting
```

- `engine`은 지금 틱이 일하고 있는지다. 일하고 있으면 그 프로세스 번호가 나온다.
- `heartbeat`는 틱이 일하는 동안에만 나온다. 엔진이 마지막으로 살아 있다고 적은 시각, 지금 스텝과 그 시작 시각, 마지막으로 기록을 더한 시각이다. `heartbeat 2026-12-24T05:40:10.120000Z; in the step build.agent.1 since …; last record at …`처럼 보인다. 첫 시각은 10초 안쪽이어야 한다. `--json`의 `heartbeat`는 파일 내용 그대로이고, 끝난 틱의 것에는 `ended_at`이 있다.
- `request`는 일하는 엔진이 아직 읽지 않은 멈춤 요청이 있을 때 나온다.
- `waiting`이 `for the stop signal to be taken off the place the campaign is steered from`이면 GitHub의 제어 이슈에 정지 라벨이 붙어 있는 것이다. 라벨을 떼면 이어 간다([GitHub에서 캠페인 쉬게 하기](#github에서-캠페인-쉬게-하기)).
- `next`는 캠페인의 설정으로 계산한다. 엔진의 저장소가 아는 base의 `treadmill.toml`을 읽고, 네트워크로 나가지 않는다. 첫 틱 전에는 표준값으로 계산한다. 포지에는 묻지 않으므로, 틱이 도중에 죽었으면 열린 변경이 있어도 다음 이터레이션을 말할 수 있다.
- `finished`의 기본 네 결과는 이렇다. `merged`는 병합됨, `rejected`는 게이트나 수용 기준을 통과하지 못해 닫힘, `abandoned`는 계획이나 빌드가 끝까지 가지 못함, `escalated`는 사람에게 넘어감이다.
- 넘어간 변경을 사람이 정하면 `escalated` 뒤에 `(a person has merged 2, closed 1)`처럼 붙는다. 엔진이 되돌리려던 병합을 사람이 되돌렸으면 `undone`이다. `--json`의 `state.totals`에서는 `escalated_merged`, `escalated_closed`, `escalated_reverted`이고, 0이면 키가 없다. 이 기록을 남기기 전의 저널에서 정해진 것은 세지 못한다.
- 병합한 뒤의 검증에서 걸린 이터레이션이 있으면 그 줄 끝에 둘이 더 붙는다. `merged and undone`은 엔진이 병합을 되돌린 것, `merged and left broken`은 되돌리지 못했거나 병합 뒤의 base를 검증하지 못해 캠페인을 세운 것이다([병합한 뒤에 base가 깨졌을 때](#병합한-뒤에-base가-깨졌을-때)). 하나도 없으면 나오지 않는다. `--json`의 `state.totals`에는 `reverted`와 `broken`이 언제나 들어 있다.
- `failing` 줄은 이터레이션이 실패한 작업 항목이 있을 때 항목마다 나온다. 횟수가 `loop.item_max_attempts`(기본 2)에 닿은 항목은 제쳐 둔 것이다([backlog release](#backlog-release)). `--json`에서는 `state.work.item_failures`다.
- `headway` 줄은 래칫 지표가 있는 캠페인에서, 마지막으로 어느 지표가 나아진 뒤로 병합이 몇 번 이어졌는지다. 0이면 나오지 않는다. `loop.stall_after`(기본 10)에 닿으면 그렇다고 말한다([병합은 되는데 나아지지 않을 때](#병합은-되는데-나아지지-않을-때)). `--json`에서는 `state.work.headway`다.
- `budget` 줄은 한도가 있는 예산마다 하나씩, 한도 가운데 얼마를 썼는지다. 최근 24시간(`last 24 hours`), 캠페인 전체(`in all`), 열려 있는 이터레이션 순서다. 다 쓴 것에는 `(used up)`이 붙는다. 한도가 없는 예산은 나오지 않는다. 틱도 끝날 때 같은 것을 `used:` 줄로 말한다. 한도는 `next`와 같은 설정에서 읽는다. `--json`에서는 `budget`이다.
- 한도와 상관없이 지금까지 쓴 시간, 토큰, 비용, 에이전트 호출 수는 `--json`의 `state.budget.total`에 있다. 호출 하나하나의 값은 원장의 `budget.charged` 기록에 있다.

경고는 표준 오류로, `--json`에서는 `warnings` 배열로 나온다.

### history

이터레이션을 하나씩 보여 준다. 언제 시작했고, 얼마나 걸렸고, 어떻게 끝났고, 왜 실패했고, 얼마를 썼는지다. 저널을 처음부터 읽기만 하고 잠금을 잡지 않으므로 엔진이 도는 중에도 쓸 수 있다.

```
treadmill history --campaign demo
treadmill history --campaign demo --last 0        # 전부
treadmill history --campaign demo --iter 12       # 하나를 단계까지
treadmill history --campaign demo --json
```

```
the last 3 of 14 iterations (--last 0 shows all), times in UTC
   12  2026-12-24 05:10      41m  merged     task-000012: Parse the header
       spent $0.42, 15k tokens, 3 agent runs
   13  2026-12-24 05:52      12m  rejected   task-000013: Add the cache
       build failed, gate_failed: the gate `test` failed; spent $0.18, 6.1k tokens, 2 agent runs
   14  2026-12-24 06:05        -  open, in build  task-000014: Speed up the lexer
```

- 오래된 것이 위, 새것이 아래다. 기본은 마지막 20개이고 `--last N`으로 바꾼다.
- **걸린 시간은 시작부터 끝까지다.** 일시 정지, 대기, 엔진이 없던 시간이 들어 있다. 프로세스가 실제로 돈 시간은 쓴 것 쪽에 있다(`--json`의 `spent.wall_clock_ms`).
- 끝은 `merged`, `rejected`(검증에서 떨어져 닫음), `abandoned`(변경을 열기 전에 그만둠), `escalated`(사람에게 넘김), `reverted`, `broken`, 그리고 아직 열려 있으면 `open`이다. 넘긴 변경을 사람이 정한 뒤에는 `escalated, then merged`나 `escalated, then closed`로 나온다.
- 실패한 이유는 마지막으로 실패한 단계와 그 종류, 설명의 첫 줄이다. 단계는 다 지났는데 병합 앞에서 닫혔거나 사람에게 넘어갔으면 엔진이 적은 그 이유가 나온다. 단계가 실패했다가 다시 해서 병합된 이터레이션에는 적지 않는다.
- `--iter N`은 이터레이션 하나를 단계별로 보여 준다. 단계마다 몇 번째 시도인지, 걸린 시간, 끊겼다가 이어받은 횟수, 쓴 것이 나오고, 실패의 설명 전체와 변경의 주소가 나온다. `attempt`는 단계를 맡은 엔진의 수이고(엔진이 죽어 이어받으면 는다), 게이트에 걸려 에이전트를 다시 부른 횟수는 `again:` 줄에 나온다.
- 빌더의 마지막 호출이 시간 초과처럼 끝까지 가지 못했는데 남긴 것이 게이트를 통과하면 그대로 판정받고 병합될 수 있다. 그때 목록과 `cut off:` 줄, 이터레이션의 `report.md`가 그 사실을 말한다.
- **기록이 유실된 저널.** 상태 사본이 아는 마지막 기록이 저널에 없으면 `status`와 같은 경고가 표준 오류에 나오고(`--json`에서는 `warnings`), 남은 기록으로 만든 것을 보여 준다. 그때 보이는 것은 캠페인이 한 일의 전부가 아니다. `report`도 같다.
- `--json`의 `rows[]`는 같은 것을 담는다. `iter`, `started_at`, `finished_at`, `took_ms`, `outcome`, `change`, `change_url`, `item`, `title`, `failure{phase, reason, detail}`, `decided`(병합하지 않은 이유), `by_a_person`(넘긴 변경을 사람이 어떻게 했는지. `merged`, `closed`, `reverted`), `sent_back`(돌려보낸 빌드 수), `cut_short`(빌더의 마지막 호출이 끝까지 가지 못했으면 그 끝), `spent`, `estimated`, `phases[]`.

### report

기간을 정해 합쳐서 보여 준다. 몇 개가 어떻게 끝났는지, 왜 실패했는지, 얼마를 썼는지, 얼마나 걸렸는지다. `history`처럼 읽기만 한다.

```
treadmill report --campaign demo                 # 캠페인 전체
treadmill report --campaign demo --since 24h
treadmill report --campaign demo --since 7d --json
```

```
campaign demo, 2026-12-17 07:00 to 2026-12-24 07:00 UTC

finished: 42 iterations (1 open)
  abandoned      2    5%
  escalated      1    2% (a person has merged 1)
  merged        31   74%
  rejected       8   19%

why the ones that were not merged failed:
  build      gate_failed            6
  experiment regression             2
  plan       invalid_output         2

spent: 9h 12m of process time, 1.4M tokens in, 310k out, $13.02, 151 agent runs
  for each merged change: 17m of process time, 53k tokens, $0.41
  build      6h 40m of process time, 1.1M tokens in, 250k out, $10.10, 71 agent runs
  ...

how long an iteration took, start to finish: median 22m, nine in ten within 1h 5m, shortest 4m, longest 3h 10m
  build      median 14m, nine in ten within 40m, shortest 2m, longest 2h 2m (45 runs)
  ...

waited:
  rate_limited: 3 times, 2h 10m in all
```

- **기간.** `--since`는 지금부터 얼마나 거슬러 갈지다(`24h`, `7d`, `90m`). 없으면 캠페인 전체다.
- **무엇을 세나.** 이터레이션은 그 기간에 *끝난* 것을 센다. 쓴 것은 그 기간에 기록된 것을 모두 더한다. 그래서 기간 앞에서 시작해 안에서 끝난 이터레이션은 개수에는 들어가고, 그 비용은 기간 안에 쓴 만큼만 들어간다.
- **병합 하나에 든 것**은 기간에 쓴 것 전부를 병합된 수로 나눈 값이다. 넘긴 것을 사람이 병합한 것도 병합으로 센다. 실패한 이터레이션에 쓴 것도 들어 있다. 병합 하나를 얻는 데 실제로 든 값이기 때문이다.
- **걸린 시간의 분포**는 중앙값, 열에 아홉이 들어온 값, 가장 짧은 것과 긴 것이다. 모두 실제로 잰 값 가운데 하나다(보간하지 않는다). `timeouts`와 `budget`의 한도를 정할 때 이 값을 본다.
- **대기**는 기간과 겹친 만큼만 더한다. 사유는 원장에 적힌 그대로다.
- 엔진이 캠페인을 세운 횟수는 마지막 줄에 나온다. 사람이 세운 것은 세지 않는다.
- 숫자는 보이는 자리에서 반올림한다. "nine in ten within"만 올린다. 토큰은 썼는데 비용이 잡히지 않은 모델(로컬 서버가 그렇다)은 `$0.00`이 아니라 `no cost reported`로 나온다.
- `--json`은 `finished`, `open`, `outcomes{}`, `failures[[단계, 종류, 횟수]]`, `spent`, `estimated`, `spent_by_phase{}`, `iteration_took{count, shortest_ms, median_ms, p90_ms, longest_ms}`, `phase_took{}`, `waits[[사유, 횟수, ms]]`, `halts`를 낸다.

### pause, stop, resume

```
treadmill pause --campaign demo --reason "주말 점검"
treadmill stop --campaign demo --reason "잘못된 방향"
treadmill resume --campaign demo
```

`pause`는 새 작업이 시작되지 않게 한다. `stop`은 거기에 더해, 일하는 엔진이 **지금 돌리고 있는 것**(에이전트나 게이트)을 끝내게 한다. `resume`은 일시정지나 정지(halted)를 푼다. 차단기로 정지했던 캠페인은 관찰 상태로 돌아온다. 다음 이터레이션이 또 실패하면 바로 다시 정지한다.

같은 명령을 두 번 내려도 오류가 아니다. 이미 그 상태면 그렇다고 알리고 아무것도 기록하지 않는다. 정지된 캠페인에 `pause`를 내리면 종료 코드 6이다.

**엔진이 일하는 중일 때.** 원장에는 엔진만 쓸 수 있으므로, `pause`와 `stop`은 요청을 파일(`control/request.json`)로 남기고 0으로 끝난다. 엔진은 스텝 사이마다 그 파일을 본다.

| 명령 | 일하는 엔진의 반응 | 잃는 것 |
|---|---|---|
| `pause` | 돌던 스텝을 끝까지 하고, 결과를 기록하고, 캠페인을 일시정지한다 | 없음 |
| `stop` | 돌던 에이전트나 게이트를 끝내고(`SIGTERM`, 10초 뒤 `SIGKILL`) 캠페인을 일시정지한다 | 끊긴 호출 하나. `resume` 뒤에 그 스텝을 다시 한다 |

둘 다 열려 있던 단계는 "일부러 놓았다"로 기록되어 시도 횟수를 쓰지 않는다. `resume`하면 같은 시도 번호로 이어진다.

- 요청이 아직 읽히지 않았을 때 `resume`을 내리면 요청을 거둔다. 엔진은 멈추지 않고 계속 간다.
- 엔진이 요청을 읽기 전에 틱이 끝났으면, 다음 틱이 무엇보다 먼저 그 요청을 읽고 일시정지한다. 요청은 사라지지 않는다.
- `status`와 `doctor`가 기다리는 요청을 보여 준다.
- 거둘 요청이 없는 `resume`, 그리고 `attach`, `doctor`, `ledger accept-loss`처럼 캠페인을 잠가야 하는 그 밖의 명령은 엔진이 일하는 동안 종료 코드 5로 거절한다.
- **`resume`과 `backlog release`는 3초까지 기다린다.** 상주하는 엔진(`treadmill run`)은 쉬는 캠페인도 주기마다 들여다보고, 그때마다 잠금을 잠깐 잡는다. 그 순간에 마주친 것은 일하는 엔진을 만난 것이 아니므로 기다렸다가 한다. 엔진이 정말 일하는 중이면 3초 뒤에 종료 코드 5다.

### watchdog

```
treadmill watchdog --campaign demo
treadmill watchdog --campaign demo --no-progress 2h --max-wait 12h --json
treadmill watchdog --campaign demo --notify
```

캠페인이 너무 오래 조용한지 본다. 틱을 부르는 타이머와 **다른** 타이머에 건다. 엔진이나 그 타이머가 사라졌을 때 사람에게 알려 주는 마지막 줄이다. `state.json`과 `heartbeat.json`만 읽는다. 락을 잡지 않고, 저널과 git과 포지를 건드리지 않고, 아무것도 쓰지 않는다.

알릴 것이 없으면 `nothing to report`와 종료 코드 0이다. 있으면 사유를 표준 오류에 한 줄씩 적고 **종료 코드 7**로 끝난다.

| 알리는 경우 | 말 |
|---|---|
| 엔진이 캠페인을 세웠다(차단기, 복구할 수 없는 오류) | `the campaign is halted since …: circuit breaker, after 3 failed iterations in a row. …` |
| 같은 것을 `--max-wait`(기본 `24h`)보다 오래 기다린다 | `the campaign has waited for human_review since … (1d 1h), longer than 1d` |
| 할 일이 있는데 `--no-progress`(기본 `6h`)보다 오래 기록이 없고, 엔진이 살아 있다 | `an engine is running (process 4242) and has recorded nothing for 6h 1m, longer than 6h: it is in the step build.agent.1 since …. It may be stuck; …` |
| 같은데 엔진이 없다 | `nothing was recorded for 6h 1m, longer than 6h, and no engine shows a sign of life. Check that whatever runs treadmill tick (a timer, cron) still does` |

- **알리지 않는 것.** `pause`한 캠페인, 운영자가 정지시킨 캠페인, 끝나는 시각이 아직 남은 대기, `--max-wait` 안쪽의 사람 대기.
- **기한이 지난 대기는 그 시각부터 센다.** 그때부터는 엔진이 이어 갈 차례이기 때문이다.
- **`--no-progress`는 가장 긴 스텝보다 길게 잡는다.** 에이전트 호출 하나가 도는 동안에는 기록이 늘지 않는다. 실행기의 `timeout`보다 짧으면 일하는 엔진을 굳었다고 한다.
- **조건이 이어지면 돌 때마다 7이다.** 이미 알렸는지 기억하지 않는다. 같은 알림을 줄이는 것은 알림을 받는 쪽에서 한다.
- **`--notify`.** 찾은 것을 웹훅으로도 보낸다([웹훅으로 알림 받기](#웹훅으로-알림-받기)). 같은 문제는 처음 보낸 뒤 1, 2, 4, 8, 16시간 뒤에 한 번씩 다시 보내고 그 뒤로는 보내지 않는다. 문제의 종류가 바뀌면 바로 보내고, 사라지면 한 번 알린다. 보낸 것은 상태 디렉터리의 `watchdog.json`에 적는다. 이 옵션 없이는 감시가 아무것도 쓰지 않는다. 웹훅이 실패해도 종료 코드는 7이고, 경고가 표준 오류에 나오며, 다음 감시가 다시 보낸다.
- `--json`은 `{"checked_at", "campaign", "findings": [...], "alert"}`를 표준 출력에 내고 종료 코드는 같다. `alert`는 웹훅에 한 일이다. `off`(옵션이 없거나 주소가 없음), `none`(보낼 것이 없음), `sent`, `held`(이미 알렸고 아직 다시 보낼 때가 아님), `failed`, `recovered`.
- 캠페인이 없거나 `state.json`을 읽지 못하면 7이 아닌 다른 코드로 끝난다. "감시가 고장 났다"와 "캠페인을 봐야 한다"를 구분하기 위해서다.

### backlog release

```
treadmill backlog release 0012 --campaign demo
```

엔진은 백로그에서 무엇을 할지를 계획 에이전트에게 맡기되 순서를 정해 준다. 결함(`source`가 `regression`이나 `experiment`)이 먼저고, 사람이 올린 항목이 다음이고, 나머지가 마지막이다. 같은 묶음에서는 `priority` 숫자가 작은 것이 먼저다. 순서는 base 브랜치의 백로그로 정한다. 그 순서를 어긴 계획은 받아들이지 않는다.

어떤 항목을 계획한 이터레이션이 두 번(`loop.item_max_attempts`) 실패하면 엔진은 그 항목을 **제쳐 둔다**. 캠페인은 멈추지 않고 다른 항목을 하며, 할 항목이 없으면 계획 에이전트가 새 항목을 쓴다. 항목 파일은 그대로다. `status`의 `failing` 줄이 어느 항목이 몇 번 실패했는지 보여 준다.

```
failing     0012: 2 failed iterations since it was last merged or released
```

이 명령은 그 횟수를 지워 항목을 다시 고를 수 있게 한다. 원장에 `item.released`로 남는다.

```
released 0012 (2 failed iterations forgotten); it can be planned again
```

- 풀기 전에 항목을 보자. 두 번 실패했다면 항목이 너무 크거나 수용 기준이 맞지 않을 수 있다. 항목 파일을 고치거나 쪼개서 base에 올린 다음에 푸는 것이 보통이다. 그만둘 항목이면 `status = "dropped"`로 바꿔 올리면 되고, 풀 필요는 없다.
- 쌓인 실패가 없는 항목에는 아무것도 기록하지 않는다.
- 세는 것은 항목에 대해 말해 주는 실패다. 실행기를 띄우지 못했거나 엔진이 거듭 죽어서 끝난 이터레이션, 사람에게 넘긴 이터레이션은 세지 않는다. 병합된 뒤에 되돌려진 이터레이션은 센다.
- 문서, 리팩터링, 잡일(`loop.streak_kinds`)이 세 번(`loop.kind_max_streak`) 이어서 병합되면, 다른 종류의 열린 항목이 있는 동안 그 종류는 차례를 넘긴다. 이것은 풀 것이 없다. 다른 종류가 한 번 병합되면 돌아온다.
- 계획 에이전트가 새로 쓴 항목의 제목이 백로그에 있는 항목과 같으면 받지 않는다. 끝났거나 버린 항목과도 견준다. 덤으로 넣은 것이면 `dropped`로 들어간다. 사람이 올린 항목에는 이 규칙이 없다. 에이전트가 되풀이해야 하는 일이면 사람이 항목을 올린다.
- 엔진이 일하는 동안에는 종료 코드 5로 거절한다. 틱 사이에 내린다.

### ledger verify

```
treadmill ledger verify --campaign demo
```

모든 기록의 해시와 사슬, 세그먼트 이름과 순번을 검사한다. 읽기만 한다. 상태 사본이 있으면 거기 적힌 마지막 확인 기록이 저널에 아직 있는지도 본다.

- **상태 사본도 견준다.** 엔진은 틱마다 저널을 처음부터 읽지 않고 `state.json`의 상태에서 이어 간다(하루에 한 번은 처음부터 읽는다). 이 명령은 저널을 처음부터 재생한 상태와 사본의 상태가 같은지 본다. 다르면 종료 코드 3이고, `state.json`을 지우면 다음 명령이 저널에서 다시 만든다.
- `--json`의 `kept_state`가 그 결과다. `agrees`(같다), `none`(이어 갈 상태가 없다. 사본이 없거나, 다른 버전이 썼거나, 손으로 고쳐졌다. 다음에 쓰는 명령이 새로 쓴다), `behind`(사본이 한 걸음 뒤에 있다. 엔진이 기록과 사본 사이에서 죽었을 때다), `unchecked`(저널이 재생되지 않아 견주지 못했다. `status`가 이유를 말한다).
- 저널이 길면 오래된 부분의 손상은 이 명령이 가장 먼저 찾는다. 타이머에 걸어 두어도 된다.

### ledger accept-loss

```
treadmill ledger accept-loss --campaign demo
treadmill ledger accept-loss --campaign demo --confirm
```

확인된 적 있는 기록이 저널에서 사라졌을 때 쓰는 출구다. `--confirm` 없이 실행하면 무엇을 포기하게 되는지만 알려 준다. `--confirm`을 주면 남은 저널에서 계속하기로 하고, 그 사실을 `ledger.rewound` 기록으로 남긴다.

### ledger restore

```
treadmill --state-dir /var/lib/treadmill/demo ledger restore --repo https://example.com/team/game.git
treadmill --state-dir /var/lib/treadmill/demo ledger restore --repo /srv/git/game.git --branch treadmill/ledger --campaign demo
```

레포의 브랜치에 둔 저널의 사본에서 캠페인을 되살린다. 캠페인이 `[ledger] mirror = "branch"`로 사본을 두고 있었어야 한다. 절차와 주의는 [저널의 사본과 다른 기계에서 이어받기](#저널의-사본과-다른-기계에서-이어받기)에 있다.

```
restored campaign demo into /var/lib/treadmill/demo from the branch treadmill/ledger of /srv/git/game.git: 126 records, up to record 126 (commit 7269ba1a90b1 of that branch)
the branch treadmill/ledger now ends at record 128, written from here
not restored, because the copy holds the journal and nothing else: working trees, the output of earlier runs, measurements, and the change records of the local forge
the campaign is paused. Make sure the engine that wrote the copy is stopped for good, then run `treadmill resume`
```

- **빈 자리에만 한다.** 상태 디렉터리에 원장이 이미 있으면 종료 코드 6으로 거절한다. 원격에 가기 전에 본다.
- `--branch`의 기본값은 `treadmill/ledger`다. `treadmill/` 아래의 이름만 받는다(아니면 2).
- `--campaign`을 주면 사본이 그 이름의 캠페인 것인지 확인한다. 아니면 6이다.
- 브랜치가 없거나, 저널이 아니거나, 검증을 통과하지 못하거나, 이터레이션 한가운데에서 끝나는 저널이면 6이다. 어느 경우에도 원장 자리에 아무것도 남기지 않는다.
- 되살린 캠페인은 일시정지로 선다. `resume` 전에는 틱이 아무것도 하지 않는다. 명령이 도중에 죽어도 같다. 저널을 놓기 전에 일시정지 요청을 남겨 두므로, 그 뒤의 첫 틱이 캠페인을 일시정지시키고 끝난다.
- 되살리자마자 그 사실을 적은 기록(`ledger.restored`와, 일시정지했으면 `campaign.paused`)을 사본에 올린다. 이때부터 사본은 이 상태 디렉터리의 것이다. 이 푸시가 "다른 쪽이 먼저 썼다"로 거절되면 그사이에 다른 엔진이 일한 것이고, 명령은 그렇게 말하며 6으로 끝난다. 푸시가 다른 이유로 실패하면 경고만 하고, 다음 틱이 올린다.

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
sandbox     none: commands run as the engine's user
executors   cloud: preset claude-code v1, runs `claude -p --output-format stream-json --verbose --permission-mode acceptEdits`, prompt by stdin, usage from claude-json, at most 45m and 15m of silence, also sees ANTHROPIC_API_KEY
            local: runs `./agent.sh {prompt_file}`, prompt by file, usage from nothing (time only), at most 20m
phases      plan: cloud, build: local, feedback: cloud
merge       mode review; left to a person above 800 lines or 40 files; dependency files: review
```

설정에 실험과 지표가 있으면 `gates` 아래에 `experiments`와 `metrics` 줄이 더 나온다([실험과 지표](#실험과-지표)). 끝에는 저널의 사본을 두는지 말하는 `ledger` 줄이 있다. `ledger      no copy of the journal is kept outside the state directory`이거나 `ledger      a copy of the journal is kept on the branch treadmill/ledger of the repository`다.

`executors` 줄은 프리셋과 설정을 합친 **최종 명령줄**이다. 에이전트로 무엇이 실행되는지는 이 줄을 보면 된다. 실행기가 없으면 `executors   none`이고, 그 설정으로는 게이트만 돌릴 수 있다.

문제가 있으면 찾은 것을 전부 키 경로와 함께 표준 오류에 적고 종료 코드 2로 끝난다. 모르는 키(오타 포함)와 TOML 문법 오류는 줄과 칸을 알려 준다. 토큰처럼 보이는 값이 들어 있으면 값을 다시 찍지 않고 키 경로만 알려 준다.

통과했지만 다시 볼 만한 것은 경고로 알린다.

- 필수 게이트가 하나도 없다.
- 예산이 하나도 없다.
- 토큰 한도나 비용 한도가 있는데, 쓰이는 실행기가 그것을 보고하지 않는다. 그 한도는 그 실행기가 쓴 것을 보지 못한다. `usage_parser = "none"`인 실행기는 토큰도 비용도 보고하지 않고, `codex-jsonl`은 비용을 보고하지 않는다. 이런 실행기에는 시간(`wall_clock`)과 실행 횟수(`agent_runs`) 한도를 건다.
- 어느 단계도 쓰지 않는 실행기가 있다.
- 어느 지표도 읽지 않는 실험이 있다. 캠페인은 그 실험을 돌리지 않는다.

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
- **지금 서 있는 폴더에서 돈다.** 캠페인의 판정은 커밋을 새로 내려받은 것과 같은 폴더에서 하므로 `.gitignore`가 무시하는 파일(빌드 산출물, `.env`, 내려받은 패키지)이 없다. 여기서는 통과하고 캠페인에서는 실패한다면 `git clone`한 새 폴더에서 이 명령을 돌려 본다.
- 설정에 `[sandbox] kind = "bwrap"`이 있으면 가둔 채로 돌린다([게이트와 실험 가두기](#게이트와-실험-가두기)). 이 명령은 엔진의 상태 디렉터리를 모르므로 그것만 빼고 똑같이 가린다.
- 게이트마다 프로세스 그룹을 따로 만든다. 타임아웃, 유휴 시간, 출력 상한 중 하나에 닿으면 그룹 전체에 `SIGTERM`을 보내고 10초 뒤 `SIGKILL`을 보낸다. 게이트가 띄운 도우미 프로세스도 함께 끝난다. `setsid`로 새 세션을 만들어 나간 프로세스는 잡지 못한다.
- 선언한 순서대로 돌고, 이웃한 `parallel = true` 게이트끼리만 동시에 돈다.
- 필수 게이트가 실패하면 뒤의 게이트는 돌리지 않는다(`not run`). `--keep-going`을 주면 끝까지 돌린다.
- `--time-limit`은 실행 전체에 주는 시간이다. 각 게이트의 타임아웃은 남은 시간으로 잘리고, 시간이 다 되면 남은 게이트는 돌리지 않는다.
- 이름을 주면 `--stage`와 상관없이 그 게이트만 돈다. 순서는 명령행이 아니라 설정의 순서다.

출력은 게이트와 시도마다 `<이름>.<시도>.stdout`, `<이름>.<시도>.stderr` 파일로 남는다. 위치는 `--out-dir`이고, 없으면 임시 디렉터리 아래에 소유자만 읽을 수 있는 새 디렉터리를 만들어 마지막 줄에 알려 준다. 이 디렉터리는 지우지 않는다. 스트림마다 1MiB까지 남기고 넘으면 머리와 꼬리를 남긴다. 화면에는 실패한 게이트의 출력 끝부분만 보여 주며, 터미널 제어 문자는 걸러 낸다.

`failure`는 실패의 지문이다. 시각, 소요 시간, 주소, 절대 경로처럼 실행마다 달라지는 부분을 걸러 낸 뒤의 해시라서, 두 번의 실행에서 값이 같으면 같은 모양으로 실패한 것이다. 엔진은 이 값으로 "고치고 실패하고"의 반복을 알아챈다.

`--json`은 같은 내용을 기계가 읽는 형태로 낸다. `report.verdict.verdict`가 `pass` 또는 `fail`이고, `report.results[]`에 게이트별 `status`(`passed`, `flaky`, `failed`, `not_run`)와 시도별 종료 종류(`exited`, `signaled`, `timed_out`, `stalled`, `output_limit`, `cancelled`), 종료 코드, 소요 시간, 출력 파일 경로가 들어 있다.

**중간에 멈추기.** `Ctrl-C`(`SIGINT`), `SIGTERM`, `SIGHUP`을 받으면 돌고 있는 게이트를 위와 같은 방법으로 끝내고, 그때까지의 결과를 출력한 뒤 종료 코드 1로 끝난다. 게이트 프로세스를 남기지 않기 위해 시그널을 한 번 더 보내도 바로 죽지 않는다. 늦어도 유예 시간(10초) 안에 끝난다.

### experiment run

```
treadmill experiment run                 # 지표가 읽는 실험 전부
treadmill experiment run playthrough     # 이름으로 고르기
treadmill experiment run --workdir ../worktree --time-limit 1h --out-dir ./out
treadmill experiment run --json
```

실험을 엔진이 돌리는 방식 그대로 돌리고, 지금의 트리에서 캠페인이 무엇을 재게 되는지 보여 준다. 실험을 새로 쓰거나 고칠 때, 그리고 캠페인에 넣기 전에 수치가 제대로 나오는지 볼 때 쓴다. 다른 커밋과 비교하지는 않는다. 비교는 캠페인이 한다([실험과 지표](#실험과-지표)).

```
playthrough  trial 1    ok       2 numbers, 41.2s
playthrough  trial 2    ok       2 numbers, 39.8s
playthrough  trial 3    ok       2 numbers, 40.5s
size         trial 1    ok       1 number, 0.3s

playthrough.completion_rate  0.78        higher is better, may not fall by more than 0.02, at least 0.5
playthrough.turn_ms          225         lower is better; written down, decides nothing
size.binary_kb               8420        lower is better, at most 20000

took     2m2s
output   /tmp/treadmill-experiments-4242-1796950000000000
```

위는 시행, 아래는 그 시행들을 합친 지표다. 지표 줄의 오른쪽은 캠페인이 그 지표에 묻는 것이다. `may not fall by more than`으로 시작하는 래칫은 여기서는 보지 않는다. 비교할 커밋이 없기 때문이다. 범위(`at least`, `at most`)는 본다.

종료 코드는 다음과 같다.

- 0: 판정에 쓰는 지표가 모두 값을 얻었고 범위 안이다.
- 1: 판정에 쓰는 지표에 값이 없거나, 값이 범위 밖이거나, 고른 실험이 아무것도 내놓지 못했거나, 중간에 멈췄다. 캠페인이라면 변경이 닫혔을 경우다. 마지막 줄이 이유를 말한다.
- 2: 설정에 없는 실험 이름을 줬다.

```
playthrough.completion_rate  0.78        higher is better, may not fall by more than 0.02, at least 0.9  <- is 0.78, below the least allowed, 0.9
treadmill: the experiments did not give what a campaign needs: playthrough.completion_rate is 0.78, below the least allowed, 0.9
```

돌리는 방식은 [gate run](#gate-run)과 같고, 다른 점은 다음이다. 근거는 [계획서 07](../plan/07-experiments-and-oracle.md) 3.1절에 있다.

- 이름을 주지 않으면 **어느 지표가 읽는 실험만** 돈다. 캠페인이 하는 것과 같다. 이름을 주면 지표가 읽지 않는 실험도 돈다.
- 시행은 차례로 돈다. 시행마다 환경 변수 넷을 받는다. `TREADMILL_EXPERIMENT`(실험 이름), `TREADMILL_TRIAL`(1부터 세는 시행 번호), `TREADMILL_SEED`(시행 번호와 같은 값), `TREADMILL_OUT`(이 시행만의 빈 디렉터리).
- 수치는 `$TREADMILL_OUT/metrics.json`에 `{"이름": 숫자}` 하나로 적는다. 파일 이름은 설정의 `metrics_file`로 바꾼다. 다른 곳에 쓴 파일은 읽지 않는다.
- 한 시행이 아무것도 내놓지 못하면(`NOTHING`) 그 실험의 남은 시행은 돌지 않는다(`not run`). 다른 실험은 계속 돈다. 그 시행의 표준 오류 끝부분을 화면에 보여 준다.
- `--time-limit`은 실행 전체에 주는 시간이다. 다 되면 남은 시행은 돌지 않는다.

출력은 `<실험>.<시행>.stdout`, `<실험>.<시행>.stderr` 파일로, 시행이 쓴 파일은 `<실험>/<시행>/` 디렉터리에 남는다. 위치는 `--out-dir`이고, 없으면 임시 디렉터리 아래에 소유자만 읽을 수 있는 새 디렉터리를 만들어 마지막 줄에 알려 준다.

`--json`은 같은 내용을 기계가 읽는 형태로 낸다. `report.trials[]`에 시행별 종료 방식(`end`), 종료 코드, 수치(`values`)가, `metrics[]`에 지표별 값(`value`), 규칙(`rule`), 걸린 것(`problem`)이 들어 있다. 출력 파일의 위치는 `out_dir`이다.

## 사람에게 넘어온 변경

엔진이 병합하지 않고 사람에게 넘기는 경우가 있다. 병합 모드가 `review`일 때(기본값)는 통과한 변경 전부가 그렇고, `auto`일 때는 정책에 걸린 변경만 그렇다. 보호 경로를 건드렸거나, 의존성 파일을 건드렸거나, 테스트 파일을 지웠거나, 변경이 상한보다 크거나, base가 거듭 움직여 세 번을 따라가도 병합하지 못한 경우다. 이터레이션은 `escalated`로 끝나고, 틱은 이렇게 알린다.

```
now:  waiting for a person to decide the change of iteration 1 (branch treadmill/i000001): merge it into the base branch, or delete the branch to turn it down
```

**캠페인은 그 결정을 기다린다.** 다음 이터레이션을 시작하지 않는다. 결정되지 않은 변경 위에 일을 쌓지 않기 위해서다. 틱은 불릴 때마다 결정이 났는지 보고, 아니면 바로 끝난다(종료 코드 0).

무엇이 넘어왔는지는 세 군데서 본다.

- 변경 자체: 대상 레포의 `treadmill/i000001` 브랜치. `git log main..treadmill/i000001`, `git diff main...treadmill/i000001`.
- 넘긴 이유와 실험 결과: `<상태 디렉터리>/forge/changes/treadmill~i000001.json`의 `comments`. `treadmill:i000001:review`가 이유, `treadmill:i000001:experiment`가 게이트와 수용 기준의 결과다.
- 과정: `<상태 디렉터리>/runs/i000001/report.md`와 그 옆의 프롬프트, 출력.

결정은 평범한 git으로 한다. `local` 포지에는 병합 버튼이 없고, 대상 레포의 상태가 곧 결정이다.

| 결정 | 하는 일 | 엔진이 다음 틱에 하는 일 |
|---|---|---|
| 받아들인다 | 브랜치의 커밋이 base에 들어가게 한다. 가장 간단하게는 `git push <레포> treadmill/i000001:main`(빨리감기). 로컬에서 병합해 올려도 된다 | 병합된 것으로 기록하고 남은 브랜치를 지운 뒤 다음 이터레이션을 시작한다 |
| 물리친다 | 대상 레포에서 브랜치를 지운다. `git push <레포> --delete treadmill/i000001` | 닫힌 것으로 기록하고 다음 이터레이션을 시작한다. 엔진 저장소(`repo/`)의 로컬 브랜치는 남는다. 나중에 들여다볼 수 있게 하려는 것이다 |
| 고쳐서 받아들인다 | 브랜치에 커밋을 더한 뒤 위처럼 base에 넣는다 | 받아들인 것과 같다 |

- 받아들인 변경에는 백로그 항목의 상태 변경(`status = "done"`)과 보고서가 함께 들어 있다. 따로 손댈 것이 없다.
- 물리친 변경의 백로그 항목은 `open`으로 남는다. 다음 이터레이션이 다시 고를 수 있다. 다시 고르지 않게 하려면 항목 파일의 상태를 `dropped`로 바꿔 base에 넣는다.
- 그 이터레이션의 결과는 `escalated`로 남고, 사람이 어떻게 정했는지가 그 옆에 적힌다. `status`, `history`, `report`가 보여 주고, 다음 계획 에이전트도 `left for a person, who merged it`이라고 읽는다. 저널에서는 `wait.cleared`의 `change`다.
- 스쿼시나 리베이스로 넣어도 된다. 커밋이 남지 않으므로 엔진은 내용으로 알아본다. 변경이 건드린 파일이 모두 base에서 브랜치와 같은 내용이 됐으면 병합된 것이다. 병합한 뒤 브랜치를 지워도 된다. **알아보지 못하는 경우**가 있다. 넣으면서 내용을 고쳤거나, 같은 파일을 base에서도 그 사이에 고쳤을 때다. 그때는 브랜치를 그냥 병합하거나, 넣은 뒤 브랜치를 지운다(닫힌 것으로 적힌다).
- **브랜치에서 지운 파일은 이력에 남는다.** 넘어온 변경에 빌드 산출물처럼 남기고 싶지 않은 파일이 있어 커밋을 더해 지웠다면 스쿼시로 넣는다. 그냥 병합하면 지우기 전의 커밋이 base의 이력에 함께 들어간다. 엔진이 스스로 하는 병합은 언제나 스쿼시다.
- 결정을 미루면서 캠페인도 세워 두려면 그대로 두면 된다. 틱은 기다리기만 한다.

`github` 포지에서는 같은 일이 PR의 병합과 닫기가 된다. 엔진은 넘긴 PR에 `treadmill:needs-human` 라벨을 달아 두므로 PR 목록에서 그 라벨로 걸러 볼 수 있다. 넘긴 이유와 실험 결과는 PR의 코멘트에 있고, 받아들이려면 PR을 병합하고 물리치려면 닫는다. 병합 방식은 무엇이든 된다. 엔진은 다음 틱에 PR의 상태를 읽는다.

### 의존성을 건드린 변경

의존성 파일은 프로젝트가 무엇을 내려받아 실행하는지를 정하는 파일이다. 매니페스트와 잠금 파일(`Cargo.toml`, `Cargo.lock`, `package.json`, `pyproject.toml`, `requirements*.txt`, `go.mod` 등), 패키지를 어디서 받을지 적는 파일(`.npmrc`, `pip.conf`, `.cargo/` 등), 남의 코드를 둔 디렉터리(`vendor/`, `node_modules/`, `third_party/`)다. 이런 파일을 건드린 변경을 어떻게 할지는 `merge.dependencies`가 정한다.

| 값 | 엔진이 하는 일 |
|---|---|
| `"review"`(기본값) | 사람에게 넘긴다. 위와 같이 기다린다. 넘긴 이유는 `it changes what the project depends on: <파일들>`이다 |
| `"deny"` | 닫는다. 이터레이션은 `rejected`로 끝나고 캠페인은 기다리지 않고 다음으로 간다. `review` 모드에서도 닫는다 |
| `"allow"` | 다른 변경과 똑같이 판정한다. `auto` 모드에서는 `doctor`가 경고한다 |

```toml
[merge]
mode = "auto"
dependencies = "deny"                 # allow | review | deny
dependency_paths = ["deps/**"]        # 기본 목록에 더할 패턴
```

- 파일의 내용은 보지 않는다. 매니페스트에서 버전 번호만 바꿔도 걸린다.
- 계획과 빌드 에이전트는 프롬프트에서 이 규칙을 미리 듣는다. 그래도 건드리면 정책이 막는다.
- 새 프로젝트의 첫 이터레이션은 대개 매니페스트를 만든다. 기본값에서는 그 변경이 사람에게 넘어온다. 뼈대를 먼저 만들어 base에 넣어 두면 그 뒤로는 의존성을 바꾸는 이터레이션만 넘어온다.
- `allow`로 둘 때는 게이트에 의존성 감사(`cargo deny check`, `npm audit` 같은 것)를 넣어 두는 편이 좋다. 엔진은 패키지가 무엇인지 보지 않는다.

## 남이 base를 깨뜨렸을 때

이터레이션이 도는 동안 base가 움직이면 엔진은 병합 앞에서 새 base를 받아들이고 게이트를 다시 돌린다. 그때 떨어지면 변경을 닫고, 이유에 `on the final commit, which took in a base branch that had moved`라고 적는다. 이 말이 보이면 변경보다 base를 먼저 본다.

엔진은 base만 따로 게이트에 돌려 보지 않는다. base가 깨진 채로 남아 있으면 뒤의 이터레이션도 만들기에서 실패하고, 차단기의 문턱(기본 3회)에서 캠페인이 정지한다. `doctor`가 게이트를 base에서 돌려 보는 것은 아니므로, 체크아웃한 base에서 `treadmill gate run`으로 확인하고 고친 뒤 `resume`한다.

## 병합한 뒤에 base가 깨졌을 때

`auto` 모드에서 엔진이 병합한 변경에만 해당한다. 사람이 병합한 변경은 엔진이 다시 검증하지 않는다. `local` 포지에서는 일어나지 않는다. base로 올리는 푸시가 빨리감기가 아니면 실패하므로, 들어간 내용이 언제나 판정한 내용이다. 아래는 `github` 포지의 이야기다.

엔진은 변경이 base에 뒤처지지 않았을 때만 병합을 요청한다. 그런데 그 확인과 GitHub의 병합 사이에 다른 사람의 푸시가 끼어들면, GitHub가 둘을 합친 결과는 아무도 시험해 보지 않은 내용이다. 그래서 엔진은 병합이 끝나면 base에 실제로 들어간 커밋을 본다.

1. **들어간 내용이 판정한 내용과 같으면** 아무것도 돌리지 않는다. 평소에는 언제나 이쪽이다.
2. **다르면** 들어간 커밋에서 게이트 전부를 다시 돌린다. 통과하면 이터레이션은 `merged`로 끝난다.
3. **통과하지 못하면** 병합을 되돌린다. `treadmill/revert-i000001` 브랜치에 병합 직전의 내용으로 돌아가는 커밋을 하나 올리고, 그 PR을 열어 병합한다. `merge.require_ci`가 켜져 있으면 그 PR의 체크도 기다린다. 이터레이션은 `reverted`로 끝나고 실패로 센다. 백로그 항목은 `open`으로 돌아가 다음 이터레이션이 다시 고를 수 있다.

되돌리는 PR에는 게이트도 병합 정책도 적용하지 않는다. 내용이 병합 직전과 글자 하나까지 같기 때문이다.

엔진이 끝까지 되돌리지 못하는 경우가 둘 있다.

**되돌리는 PR을 열었지만 병합하지 못했다.** `merge.auto_revert = false`로 꺼 두었거나, 그 PR의 체크가 실패했거나 제때 끝나지 않았거나, `treadmill:hold` 라벨이 달렸거나, 브랜치 보호가 막은 경우다. 이터레이션은 `escalated`로 끝나고 캠페인은 사람을 기다린다. 틱은 이렇게 알린다.

```
now:  the merge of iteration 1 left the base branch failing the gates; waiting for a person to decide the change that undoes it (branch treadmill/revert-i000001): merge it to put the base branch back, or close it once the base branch is repaired in another way
```

| 결정 | 하는 일 | 엔진이 다음 틱에 하는 일 |
|---|---|---|
| 되돌린다 | 그 PR을 병합한다 | 남은 브랜치를 지우고 다음 이터레이션을 시작한다 |
| 다른 방법으로 고친다 | base를 직접 고친 뒤 그 PR을 닫는다 | 같다. 엔진은 base가 정말 고쳐졌는지 따로 확인하지 않는다. 다음 이터레이션의 게이트가 base 위에서 돌면서 드러난다 |

어떤 게이트가 실패했는지는 그 PR의 본문에, 엔진이 왜 스스로 병합하지 않았는지는 그 PR의 코멘트(`treadmill:i000001:revert`)에 있다.

**되돌리는 PR을 만들 수 없었다.** 검증하는 사이에 base가 또 움직였거나, base에 들어간 커밋이 엔진이 요청한 병합의 모양이 아닌 경우다(부모가 둘 이상이거나 첫 줄이 엔진이 준 것과 다르다). 이런 커밋을 기계적으로 뒤집으면 다른 사람의 일까지 지우거나 반만 되돌리게 되므로 엔진은 손대지 않는다. 원래 PR에 사정을 코멘트로 남기고(`treadmill:i000001:verify`), 이터레이션을 `broken`으로 끝내고, **캠페인을 일시정지한다.** 깨진 base 위에 다음 일을 쌓지 않기 위해서다.

```
now:  the campaign is paused (the merge of iteration 1 left the base branch failing the gates or unchecked, and the engine did not undo it; look at the base branch and repair it if it needs that, then resume the campaign)
```

base를 고친 뒤 `treadmill resume`으로 다시 돌린다. 여기서도 엔진은 고쳐졌는지 따로 확인하지 않는다.

**병합 뒤의 일을 끝내지 못했을 때도 같은 곳으로 온다.** 원격이나 GitHub가 한동안 답하지 않아 검증이나 되돌리기의 스텝이 다섯 번 실패했거나, 엔진이 그 단계에서 거듭 죽은 경우다. 되돌리는 PR이 이미 열려 있으면 그 PR이 사람을 기다리고(위의 첫 경우), 아니면 `broken`으로 끝나고 캠페인이 일시정지한다. 검증을 끝내지 못한 것이면 base는 멀쩡할 수도 있다. 위 문장의 `or unchecked`가 그 뜻이다. 어느 스텝이 무슨 오류로 실패했는지는 원장의 `feedback.gave_up` 스텝과 원래 PR의 코멘트에 있다. base를 확인하고 `treadmill resume`을 한다.

- `reverted`와 `broken`은 둘 다 차단기와 백오프에서 실패로 센다.
- 어떤 게이트가 어떻게 실패했는지는 `<상태 디렉터리>/runs/i000001/report.md`의 `feedback.verify` 절과 원장의 같은 이름의 스텝에 있다.
- 이 틈을 처음부터 닫는 것은 포지 쪽 규칙이다. GitHub에서는 base 브랜치 보호의 "병합 전에 브랜치를 최신으로 요구"가 그 일을 한다. 켜 두면 여기 적힌 일은 일어나지 않는다([GitHub에서 돌리기](#github에서-돌리기)의 준비 2번).

## 푸시되지 않는 변경

엔진은 커밋을 원격에 보내기 전에 그 변경을 훑어본다. 걸리면 아무것도 푸시하지 않고 이터레이션은 실패로 끝난다([계획서 08](../plan/08-security.md) 6절).

| 실패 이유 | 걸린 것 |
|---|---|
| `secret_found` | 토큰 형식, 개인 키의 머리말, 엔진이 맡은 값 |
| `file_refused` | 기계가 바로 돌리는 프로그램(ELF, Mach-O, PE), 텍스트가 아니면서 `merge.max_binary_bytes`(기본 1MiB)보다 큰 파일, 레포 밖을 가리키는 심볼릭 링크 |

```
$ treadmill history
…  build failed, file_refused: a kind of file that is not pushed: target/app (executable-binary); nothing was pushed
```

- **시작하기 전에 `.gitignore`를 만들어 둔다.** 엔진은 워크트리에 생긴 것 가운데 git이 무시하지 않는 것을 모두 커밋에 넣는다. `target/`, `node_modules/`, `dist/` 같은 산출물 폴더를 base의 `.gitignore`에 적는다. 한 번 병합된 산출물은 나중에 지워도 git의 이력에 남는다.
- **빌드가 만든 프로그램이 걸리면 에이전트에게 먼저 알린다.** 만들기의 확인에서 걸리면 게이트를 돌리지 않고, 걸린 파일의 이름과 `.gitignore`에 적으라는 말을 다음 시도에 준다. 시도를 다 써도 그대로면 이터레이션이 `file_refused`로 끝난다.
- **실행 비트가 선 스크립트는 걸리지 않는다.** 보는 것은 파일의 내용이다.
- **레포에 원래 있던 것은 세지 않는다.** 이미 들어 있는 바이너리를 고치는 변경은 지나간다. 새로 넣는 것만 걸린다.
- **큰 이미지나 데이터를 넣어야 하는 레포**는 `[merge] max_binary_bytes`를 올린다. 프로그램과 밖을 가리키는 링크는 끌 수 없다. 그런 파일은 사람이 직접 커밋한다.
- `file_refused`로 끝난 이터레이션의 브랜치는 로컬(엔진 레포)에 남는다. `secret_found`의 브랜치는 지운다.

포지로 나가는 글(변경의 제목과 설명, 코멘트, 닫는 이유, 병합 메시지)도 같은 검사를 거친다. 자격 증명 모양의 글이 든 줄은 `[removed: this line held something shaped like a credential]`로 바뀌어 올라간다.

## 교훈 파일

에이전트는 호출마다 처음부터 시작한다. 이 레포에서 배운 것(빌드 요령, 통하지 않는 방법, 건드리지 말 것)은 `.treadmill/LEARNINGS.md`에 쌓인다.

- 돌아보는(feedback) 에이전트가 이터레이션에서 배운 것을 파일 끝에 한두 줄로 더한다. 작업과 같은 변경에 실려 병합된다. 사람이 직접 적어 base에 올려도 된다.
- 그 뒤의 계획, 빌드, 돌아보기 프롬프트에 파일 내용이 들어간다.
- 프롬프트에 들어가는 양은 `loop.learnings_max_bytes`(기본 16384바이트)까지다. 파일이 더 길면 끝부분만 들어가고, 돌아보는 에이전트가 겹치는 것을 합치고 낡은 것을 지워 줄이라는 말을 듣는다. 엔진은 파일을 고치지 않는다. 0으로 두면 프롬프트에 넣지 않는다.
- 병합되지 않은 이터레이션이 적은 교훈은 남지 않는다.
- 이 파일은 에이전트가 쓰고 다음 에이전트가 읽는다. 무엇이 적히는지 사람이 보고 싶으면 `[merge] protected_paths`에 `.treadmill/LEARNINGS.md`를 더한다. 그러면 이 파일을 건드린 변경은 사람에게 넘어온다.
- `.treadmill/prompts/`에 프롬프트를 직접 둔 캠페인은 `{{learnings}}`와 `{{learnings_file}}`을 넣어야 교훈이 전해진다.

지표를 둔 캠페인의 기획 프롬프트에는 이터레이션이 시작하는 커밋에서 잰 값도 들어간다(`{{metrics}}`).

## 실험과 지표

게이트는 통과와 실패만 말한다. "느려지지 않았는가", "완주율이 떨어지지 않았는가"처럼 **수치로 답하는 질문**은 실험과 지표로 건다. 캠페인이 정한 지표를 나쁘게 만든 변경은 게이트를 통과해도 병합되지 않는다. 근거는 [계획서 07](../plan/07-experiments-and-oracle.md) 3절과 4.2절에 있다.

### 설정

```toml
[[experiment]]
name = "playthrough"
run = ".treadmill/oracle/playthrough.sh"
timeout = "30m"       # 시행 하나의 제한 시간
trials = 3            # 같은 명령을 몇 번 돌릴지

[[metric]]
name = "playthrough.completion_rate"   # <실험 이름>.<실험이 적은 키>
direction = "up"      # 클수록 좋다
ratchet = true        # 변경이 올라갈 커밋보다 나빠지면 닫는다
tolerance = 0.02      # 이만큼은 봐준다
at_least = 0.5        # 어떤 경우에도 이 아래로는 안 된다

[[metric]]
name = "playthrough.turn_ms"
direction = "down"
aggregate = "p95"     # 기록만 한다. ratchet도 범위도 없다
```

실험 스크립트는 시행마다 받은 디렉터리에 수치를 적는다.

```sh
#!/bin/sh
set -e
cargo build --release --quiet            # 재는 것은 스스로 빌드한다
./target/release/game --seed "$TREADMILL_SEED" --report "$TREADMILL_OUT/metrics.json"
# metrics.json: {"completion_rate": 0.78, "turn_ms": 225}
```

`treadmill config check`가 엔진이 이해한 것을 보여 주고, `treadmill experiment run`이 실제로 돌려 본다.

```
experiments playthrough: 3 trials, at most 30m each, numbers from metrics.json
metrics     playthrough.completion_rate: mean of 3 trials, higher is better, may not fall by more than 0.02, at least 0.5
            playthrough.turn_ms: p95 of 3 trials, lower is better; written down, decides nothing
```

### 캠페인에서 일어나는 일

1. 실험 단계에서 게이트가 통과하고 계획의 수용 기준이 충족되면, 엔진이 그 커밋에서 실험을 돌린다. 게이트에서 떨어진 변경은 재지 않는다.
2. 같은 실험을 **변경이 올라갈 커밋**(그때의 base)에서도 돌린다. 이것이 기준선이다. 이미 같은 방법으로 잰 커밋이면 적어 둔 값을 쓴다. 병합된 커밋은 판정 때 잰 값을 물려받으므로, 보통은 이터레이션마다 후보 하나만 잰다.
3. 판정에 쓰는 지표(`ratchet`이 켜졌거나 범위가 있는 것)를 하나씩 본다. 값이 없으면 불합격, 범위를 벗어나면 불합격, 기준선보다 `tolerance` 넘게 나쁘면 불합격이다.
4. 불합격이면 실험 단계가 `regression`으로 실패하고 변경은 닫힌다. 이유는 변경의 코멘트와 그 이터레이션의 요약(`runs/i000007/summary.json`)에 있고, 다음 기획 에이전트가 그 한 줄을 읽는다.

   ```
   Metrics, against the commit the change would be merged onto:

   - [ ] `size.padding`: 3, was 0 (lower is better, may not rise by more than 1)
   ```

5. 리뷰를 받아 고친 커밋이나 base를 따라잡은 커밋도 병합 전에 같은 방법으로 다시 본다. 판정받지 않은 내용은 병합되지 않는다.

계획과 빌드 에이전트는 프롬프트에서 이 규칙을 미리 읽는다. 어느 지표가 어느 방향으로 얼마나 움직이면 닫히는지다.

### 병합은 되는데 나아지지 않을 때

래칫은 나빠지는 것을 막을 뿐이고, 아무것도 나아지지 않는 변경은 통과한다. 그런 병합이 이어지면 캠페인은 바쁘기만 하다. 엔진은 래칫 지표가 하나라도 **지금까지의 최고값보다 `tolerance` 넘게** 나아진 병합을 진전으로 치고, 진전 없는 병합이 몇 번 이어졌는지 센다.

`loop.stall_after`(기본 10)에 닿으면 이렇게 된다.

- 원장에 `campaign.stalled`가 남고 [웹훅](#웹훅으로-알림-받기)으로 `stalled`가 한 번 온다.
- `status`의 `headway` 줄이 그 수를 보여 준다.
- 기획 에이전트가 프롬프트에서 그 사실과, 하던 것과 다른 일을 고르라는 말을 읽는다.

캠페인은 멈추지 않는다. 지표가 더 오를 데가 없는 것일 수도 있기 때문이다. 알림을 받으면 `history`로 무엇을 해 왔는지 보고, 할 일이 끝났으면 `pause`로 세우고, 아니면 백로그에 방향을 적은 항목을 올리거나 아직 재지 않던 것을 재는 지표를 더한다. 새 래칫 지표를 더하는 것도 진전으로 쳐서 다시 센다. 0이면 끈다. 래칫 지표가 없는 캠페인에서는 세지 않는다.

### 무엇이 되고 무엇이 비었는지 적어 두기

제품이 할 수 있다고 말하는 것을 표로 적어 두면(사양 표면), 엔진이 되는 것과 빈칸을 세고 기획 에이전트가 가장 큰 빈칸부터 본다. 레포의 `.treadmill/surface.toml`에 적는다.

```toml
[[capability]]
id = "combat.melee"
experiment = "play"                       # 이 시나리오들을 시험하는 실험. 하나뿐이면 뺀다
scenarios = ["1v1", "group", "zero-hp"]
```

그 실험은 지표 파일에 시나리오마다 1(된다)이나 0(안 된다)을 적는다. 적지 않은 것은 "시험하지 않음"이 된다.

```json
{"combat.melee.1v1": 1, "combat.melee.group": 0}
```

`treadmill experiment run`이 표를 보여 준다.

```
`.treadmill/surface.toml` lists what the product says it can do. Of its 3 scenarios, 1 pass.

The gaps, the largest first:

- `combat.melee`; failing: group; not tried: zero-hp
```

되는 시나리오의 수는 `surface.passing`이라는 지표다. 줄어드는 변경을 막으려면 `treadmill.toml`에 적는다.

```toml
[[metric]]
name = "surface.passing"
direction = "up"
ratchet = true
```

- 세는 것은 수뿐이다. 하나를 잃고 다른 하나를 얻은 변경은 통과한다. 꼭 지켜야 하는 시나리오는 `play.combat.melee.1v1`처럼 따로 지표로 적고 `at_least = 1`을 준다.
- 이 파일은 보호 경로다. 에이전트가 표를 고친 변경은 사람을 기다린다.
- `surface`는 실험 이름으로 쓸 수 없다.

### 수치가 남는 곳

수치와 출력은 상태 디렉터리에 남는다. `metrics/<커밋>.json`이 그 커밋에서 잰 지표이고, `runs/i000007/experiment/metrics-<커밋 앞 12자>/`에 시행별 출력과 `experiments.json`이 있다.

### 알아 둘 것

- **실험은 자기가 재는 것을 스스로 빌드해야 한다.** 기준선을 잴 때는 그 앞에 게이트가 돌지 않는다. 재기 전에 엔진이 무시된 파일까지 지우므로 게이트가 남긴 빌드 산출물도 없다.
- **실험 스크립트는 `.treadmill/oracle/` 아래에 둔다.** 보호 경로라서 이 디렉터리를 건드린 변경은 사람에게 간다. 다른 곳에 두면 변경이 자기 채점기를 고칠 수 있다.
- **`tolerance`는 병합마다 다시 적용된다.** 0.02씩 열 번 나빠지면 0.2다. 내려가면 안 되는 바닥이 있으면 `at_least`나 `at_most`를 함께 적는다.
- **값이 없는 것은 통과가 아니다.** 실험이 실패했거나, 제한 시간에 걸렸거나, 그 키를 적지 않았으면 판정에 쓰는 지표는 불합격이다. 기준선 쪽에만 값이 없으면 래칫은 통과시킨다. 지표를 방금 더한 캠페인의 첫 변경이 그렇다.
- **흔들리는 수치에는 `trials`와 `tolerance`를 준다.** 같은 커밋을 두 번 재서 값이 다르면 래칫이 죄 없는 변경을 닫는다. `experiment run`을 몇 번 돌려 흔들리는 폭을 먼저 본다. 시드를 받는 실험은 `TREADMILL_SEED`를 쓴다. 같은 시행은 어느 커밋에서나 같은 시드를 받는다.
- **지표가 읽지 않는 실험은 캠페인에서 돌지 않는다.** `config check`가 경고한다.
- **실험 시간은 이터레이션의 시간 예산에서 나간다.** 남은 시간이 모자라면 남은 시행은 돌지 않고 그 단계가 예산 소진으로 실패한다. 시행 수와 제한 시간을 정할 때 시간 한도(`budget`)를 함께 본다. 기준선까지 재는 이터레이션은 두 배가 든다.
- **실험과 지표의 설정을 바꾸면 적어 둔 값은 버려진다.** 명령, 시행 수, 파일 이름, 집계 방법 가운데 하나라도 바뀌면 다음 판정에서 두 커밋을 모두 다시 잰다. `tolerance`와 범위는 바꿔도 다시 재지 않는다.
- **병합된 뒤에는 다시 재지 않는다.** [병합 후 검증](#병합한-뒤에-base가-깨졌을-때)은 게이트만 본다.

## GitHub에서 돌리기

**먼저 알아 둘 것.** `github` 포지는 GitHub의 공개 문서를 따라 만들었고, 문서를 흉내 낸 대역 서버를 상대로 끝까지 시험했다. **실제 GitHub 레포에서 캠페인을 돌려 본 적은 아직 없다.** 개발 환경에는 그럴 레포와 토큰이 없다. 그래서 첫 실행은 버려도 되는 레포에서, `review` 모드로, 한 바퀴씩 지켜보면서 한다. 문서와 다르게 도는 곳이 있으면 이슈로 남겨 주면 고친다.

### 준비

1. **시험용 레포.** 엔진은 `treadmill/`로 시작하는 브랜치를 푸시하고 PR을 연다. `auto` 모드에서는 base 브랜치에 병합한다.
2. **레포 설정.** 풀 리퀘스트의 **squash 병합을 허용**해 둔다(엔진의 병합 방식은 squash 하나다. `doctor`가 확인한다). `auto` 모드로 쓸 레포라면 base 브랜치의 보호 규칙에 **"병합 전에 브랜치를 최신으로 요구"**를 켜 두기를 권한다. 엔진도 병합 직전에 뒤처짐을 확인하지만, 확인과 병합 요청 사이의 짧은 틈은 GitHub 쪽 규칙만이 닫는다([계획서 05](../plan/05-git-forge-merge.md) 6.2절).
3. **토큰.** 그 레포 하나에만 닿는 세분화 개인 토큰을 만든다. GitHub 문서가 각 요청에 요구하는 권한은 다음과 같다.

   | 권한 | 수준 | 쓰이는 곳 |
   |---|---|---|
   | Contents | 읽기와 쓰기 | 브랜치 푸시, base와의 비교, 병합 |
   | Pull requests | 읽기와 쓰기 | PR 조회, 열기, 초안 해제, 닫기, 코멘트, 사람에게 넘긴 PR의 라벨 |
   | Issues | 읽기와 쓰기 | 제어 이슈를 쓸 때만([GitHub에서 캠페인 쉬게 하기](#github에서-캠페인-쉬게-하기)). 이슈 읽기, 엔진의 알림 글, 정지 라벨 만들기 |
   | Checks | 읽기 | 체크 런 조회(`merge.require_ci`) |
   | Commit statuses | 읽기 | 커밋 상태 조회(`merge.require_ci`) |
   | Metadata | 읽기 | 레포 조회(자동으로 붙는다) |

   Workflows 권한은 주지 않는다. 워크플로 파일은 보호 경로라 어차피 사람에게 넘어가고, 이 권한이 없으면 그런 변경은 GitHub가 푸시에서 막는다. 공개 레포의 체크는 권한 없이도 읽힌다. 비공개 레포에서 체크 조회가 거절되면(틱이 GitHub의 답과 함께 알린다) 토큰의 권한을 다시 보거나 `merge.require_ci = false`로 둔다.
4. **환경 변수.** 틱과 `doctor`를 부르는 셸이나 서비스에 `TREADMILL_FORGE_TOKEN`으로 토큰을 준다. 설정 파일, 명령줄, 레포 주소에는 적지 않는다.

   ```
   read -rs TREADMILL_FORGE_TOKEN && export TREADMILL_FORGE_TOKEN
   ```

   같은 변수를 git도 쓴다. 원격이 `https` 주소이면 받아 오기와 푸시에 이 토큰을 낸다. 원격이 ssh 주소이면 git은 이 기계의 ssh 키를 쓰고, 토큰은 API 요청에만 쓰인다.
5. **curl.** `PATH`에 있어야 한다. GitHub로 가는 요청은 시스템의 curl이 보낸다. 프록시와 사설 CA는 curl이 평소 따르는 환경 변수(`HTTPS_PROXY`, `NO_PROXY`, `CURL_CA_BUNDLE`, `SSL_CERT_FILE`)를 그대로 따른다.

### 설정

base 브랜치의 `treadmill.toml`에 더한다.

```toml
[forge]
kind = "github"
# repo = "owner/name"                 # 원격 주소가 github.com/owner/name 모양이면 생략
# token_env = "TREADMILL_FORGE_TOKEN" # API 요청용 토큰의 변수 이름. git은 언제나 TREADMILL_FORGE_TOKEN
# api_url = "https://ghe.example/api/v3"   # GitHub Enterprise Server

[merge]
mode = "review"                       # 첫 실행은 review
# require_ci = true                   # github에서는 기본으로 켜져 있다. auto 모드에서만 쓰인다
# ci_timeout = "1h"
# auto_revert = true                  # 병합이 base를 깨뜨렸을 때 되돌리는 PR을 엔진이 병합할지. 끄면 열기만 한다
# dependencies = "review"             # 의존성 파일을 건드린 PR을 사람에게 넘길지(review), 닫을지(deny), 그냥 판정할지(allow)
```

캠페인은 GitHub의 주소로 붙인다.

```
treadmill attach --campaign demo --repo https://github.com/owner/name.git
treadmill doctor --campaign demo
```

```
ok    forge       github: owner/name, token from TREADMILL_FORGE_TOKEN, may write
ok    git access  git presents the token in TREADMILL_FORGE_TOKEN to the remote
```

토큰이 없거나 GitHub가 받지 않으면 `doctor`가 `forge`에서 실패하고, 틱도 에이전트를 돌리기 전에 멈춘다(종료 코드 1). 토큰의 값은 어느 출력에도 나오지 않는다.

### 한 바퀴

`treadmill tick --max-iterations 1`. 엔진이 하는 일은 `local` 포지와 같고, 보이는 곳이 GitHub다.

- BUILD가 끝나면 `treadmill/i000001` 브랜치와 **초안 PR**이 생긴다. 제목은 계획의 제목이다.
- EXPERIMENT가 끝나면 게이트와 수용 기준의 결과가 PR의 코멘트로 달린다. 다시 돌면 새 코멘트를 달지 않고 그 코멘트를 고쳐 쓴다.
- FEEDBACK에서 보고서 커밋이 붙고 초안이 풀린다. `review` 모드면 여기서 사람을 기다린다. PR을 병합하거나 닫으면 다음 틱이 이어 간다.
- `auto` 모드면 GitHub의 체크를 기다린다. 틱은 이렇게 말하고 끝난다(종료 코드 0).

  ```
  now:  waiting for the forge's checks on the change of iteration 1; the next look is due at 2026-12-11T09:30:00.000000Z
  ```

  타이머가 틱을 다시 부르면 그때 다시 본다. 체크가 전부 통과하면 squash로 병합하고 브랜치를 지운다. 하나라도 실패하면 PR을 닫고 이유를 코멘트로 남긴다. `merge.ci_timeout`이 지나도록 끝나지 않으면 병합하지도 닫지도 않고 사람에게 넘긴다.
- 병합한 뒤에는 base에 들어간 커밋이 판정한 내용과 같은지 본다. 다르고 게이트가 통과하지 못하면 `Revert "<제목>" (iteration 1)`이라는 PR을 열어 병합을 되돌린다([병합한 뒤에 base가 깨졌을 때](#병합한-뒤에-base가-깨졌을-때)).

### 사람이 끼어드는 방법

| 하고 싶은 일 | 방법 |
|---|---|
| 이 PR은 엔진이 병합하지 않게 | PR에 `treadmill:hold` 라벨을 단다. 엔진은 병합하지 않고 그 PR을 사람에게 넘긴다 |
| 직접 받아들이기, 물리치기 | PR을 병합하거나 닫는다 |
| 의존성을 바꾸는 PR은 아예 받지 않게 | `merge.dependencies = "deny"`. 엔진이 그런 PR을 닫는다. 기본값(`review`)에서는 사람에게 넘긴다([의존성을 건드린 변경](#의존성을-건드린-변경)) |
| 되돌리는 PR은 엔진이 병합하지 않게 | `merge.auto_revert = false`. 엔진은 PR을 열기만 하고 사람을 기다린다. PR 하나만 막으려면 그 PR에 `treadmill:hold` 라벨을 단다 |
| 캠페인을 세우기 | 엔진의 기계에서 `treadmill pause` 또는 `treadmill stop`. GitHub에서는 제어 이슈에 `treadmill:stop` 라벨을 단다([GitHub에서 캠페인 쉬게 하기](#github에서-캠페인-쉬게-하기)) |
| 사람을 기다리는 PR만 골라 보기 | PR 목록을 `treadmill:needs-human` 라벨로 거른다. 엔진이 사람에게 넘기는 PR에 단다 |

PR의 브랜치에 사람이 커밋을 푸시하면 엔진은 그 PR을 스스로 병합하지 않는다. 엔진이 판정한 커밋이 아니기 때문이다. 사람에게 넘기고 기다린다.

### 알아 둘 동작

- **체크가 없는 레포.** `auto` 모드에서 `require_ci`가 켜져 있는데 레포에 CI가 없으면, 엔진은 `ci_timeout`까지 기다렸다가 사람에게 넘긴다. 체크가 없는 것을 통과로 치지 않는다. CI가 없는 레포에서는 `merge.require_ci = false`로 적는다. `doctor`가 지금 설정이 어느 쪽인지 보여 준다.
- **CI는 `treadmill/` 브랜치의 PR에서도 돌아야 한다.** 워크플로가 특정 브랜치의 PR에만 걸려 있으면 체크가 생기지 않는다.
- **필수 체크만 보지 않는다.** 그 커밋에 보고된 체크 전부가 통과해야 병합한다.
- **요청 한도.** GitHub가 한도를 알리면 엔진은 알려 준 시각까지 기다린다(`rate_limit`). 실패로 세지 않는다.
- **브랜치 보호가 병합을 막으면**(필수 리뷰 등) 엔진은 GitHub의 말을 코멘트에 적고 사람에게 넘긴다. 엔진 계정은 자기 PR을 승인할 수 없다. 필수 리뷰가 걸린 레포는 `review` 모드로 쓴다.
- **squash 커밋의 첫 줄을 바꾸지 않는다.** 엔진은 병합을 요청할 때 첫 줄을 `<제목> (iteration N)`으로 준다. 되돌릴 때는 base에 들어간 커밋의 첫 줄이 그것과 같은지로 자기 병합인지 알아본다. GitHub가 그 첫 줄을 그대로 쓰는지는 문서로만 확인했다. 실제와 다르면 엔진은 되돌리지 않고 캠페인을 세운다(안전한 쪽으로 틀린다).
- **GitHub Actions 안에서 엔진을 돌릴 때.** 기본 `GITHUB_TOKEN`으로 연 PR은 워크플로를 발동하지 않는다. 체크가 생기지 않으므로 전용 토큰을 쓴다.

### GitHub에서 캠페인 쉬게 하기

엔진이 도는 기계에 들어가지 않고 캠페인을 쉬게 하는 방법이다.

1. 레포에 이슈를 하나 만든다. 제목과 본문은 자유다. 엔진은 읽지 않는다.
2. base 브랜치의 `treadmill.toml`에 그 번호를 적는다. 이 파일은 보호 경로라 사람이 병합해야 한다. 병합된 다음 이터레이션부터 쓰인다.

   ```toml
   [forge]
   kind = "github"
   control_issue = 12
   ```

3. `treadmill doctor`가 이렇게 말하면 된 것이다.

   ```
   ok    steering    issue #12 (https://github.com/owner/name/issues/12): the label treadmill:stop on it makes the campaign rest
   ```

다음 틱에 엔진이 그 이슈에 코멘트를 하나 단다. `Not held back from here.`로 시작하고, 어떻게 쉬게 하는지가 적혀 있다. 이때 `treadmill:stop` 라벨도 레포에 만들어 둔다.

**쉬게 하기.** 그 이슈에 `treadmill:stop` 라벨을 붙인다. 엔진은 다음에 무언가를 시작하려는 때에 그것을 본다.

| 엔진이 하던 일 | 일어나는 일 |
|---|---|
| 이터레이션 사이에서 쉬고 있었다 | 다음 이터레이션을 시작하지 않는다 |
| 단계를 돌리고 있었다(에이전트, 게이트) | 그 단계는 끝까지 간다. 다음 단계를 시작하지 않는다 |
| 변경을 병합하려던 참이었다 | 병합을 요청하지 않는다. PR은 열린 채로 남는다 |
| 방금 병합했고 올라간 커밋을 보는 중이었다 | 끝까지 간다. 깨졌으면 되돌리기까지 한다. 그다음에 쉰다 |

틱은 이렇게 말하고 0으로 끝난다.

```
now:  resting, because a person asked for it at the forge: the stop signal is on the place the campaign is steered from ([forge] control_issue). The campaign goes on by itself at the first tick after the signal is taken off
```

이슈의 코멘트는 `Resting.`으로 바뀌고, 언제부터인지와 캠페인이 서 있는 자리(열린 이터레이션, 다음 단계)가 적힌다. 라벨을 붙이고 틱이 한 번 돈 뒤에도 코멘트가 그대로면 엔진이 아직 보지 못한 것이다. 긴 단계가 돌고 있거나, 기한이 있는 대기 중이거나, 타이머가 꺼져 있다.

**다시 가게 하기.** 라벨을 뗀다. 다음 틱이 하던 데서 이어 간다. `treadmill resume`은 필요 없다.

알아 둘 것:

- **돌고 있는 것은 끊지 않는다.** 당장 끊으려면 엔진의 기계에서 `treadmill stop`을 쓴다.
- **라벨을 붙일 수 있는 사람은 뗄 수도 있다.** 레포의 triage 권한 이상이다. 라벨로 풀리면 안 되는 정지는 `treadmill pause`로 한다. 둘은 따로다. 일시정지한 캠페인은 라벨을 떼도 가지 않고, 라벨이 붙은 캠페인은 `resume`을 해도 가지 않는다.
- **이슈를 읽지 못하면 엔진은 아무것도 시작하지 않는다.** 이슈를 지웠거나 다른 레포로 옮겼거나 토큰에 Issues 읽기가 없으면 틱이 종료 코드 1로 끝나고, 오류에 `forge.control_issue`가 적혀 있다. 이슈를 닫는 것은 괜찮다. 닫힌 이슈의 라벨도 읽는다.
- **코멘트를 달지 못하면 경고만 낸다.** 틱의 출력에 `the engine's note on issue #12 of owner/name could not be written`이 나온다. 라벨을 보고 쉬는 것은 그대로다.
- **코멘트로는 아무것도 시킬 수 없다.** 엔진은 그 이슈의 코멘트를 명령으로 읽지 않는다.
- 이 기능도 실제 GitHub에서 돌려 본 적이 없다. 문서를 따라 만든 대역으로 시험했다.

### 첫 실행에서 봐 둘 것

1. `doctor`의 `forge`가 `may write`로 끝나는가.
2. 초안 PR이 열리고, 실험 코멘트가 하나만 달리고, 초안이 풀리는가.
3. (`auto`) 체크를 기다리는 동안 틱이 0으로 끝나고, 체크가 끝난 뒤의 틱이 병합하는가. 병합 커밋이 하나이고 그 내용이 PR의 마지막 커밋과 같은가. 그 커밋의 첫 줄이 `<PR 제목> (iteration 1)`인가.
4. 틱을 도중에 `Ctrl-C`로 끊고 다시 불러도 PR과 코멘트가 둘이 되지 않는가.
5. (제어 이슈를 쓰면) 이슈에 엔진의 코멘트가 하나 달리는가. 레포의 라벨 목록에 `treadmill:stop`이 생기는가. 라벨을 붙인 뒤의 틱이 `resting`으로 끝나고 코멘트가 `Resting.`으로 바뀌는가. 라벨을 뗀 뒤의 틱이 이어 가는가.
6. (`review` 모드이거나 변경이 사람에게 넘어가면) 그 PR에 `treadmill:needs-human` 라벨이 달리는가. 달리지 않았으면 저널의 `feedback.comment` 스텝 결과에 `not_flagged`로 GitHub의 말이 적혀 있다.

어긋난 곳이 있으면 `<상태 디렉터리>/ledger/`의 저널에서 실패한 스텝(`step.failed`)의 사유를 함께 알려 주면 된다. 사유에는 GitHub가 한 말의 앞부분이 들어 있고 토큰은 들어 있지 않다.

## 실제 에이전트로 돌리기

가짜 에이전트 다음 단계다. **이 시연은 운영자의 에이전트 계정과 한도를 쓴다.** 개발 과정에서는 실제 CLI를 돌리지 않았고, 프리셋의 옵션과 출력 형식은 공식 문서로만 확인했다([계획서 06](../plan/06-executors.md) 2.1절). 그래서 첫 실행은 작게, 지켜보면서 한다.

1. **버려도 되는 레포를 고른다.** 엔진은 그 레포에 `treadmill/`로 시작하는 브랜치를 푸시한다. 샌드박스는 켜야 돈다("게이트와 실험 가두기"). 켜지 않으면 에이전트는 운영자의 권한으로 돌고 홈 디렉터리를 읽을 수 있으니, 중요한 자격 증명이 있는 계정에서는 돌리지 않는다.
2. **레포의 base 브랜치에 설정과 임무를 넣는다.** 병합 모드는 적지 않는다. 기본값 `review`가 첫 실행에 맞다.

   ```toml
   version = 1

   [campaign]
   name = "trial"

   [budget.iteration]
   wall_clock = "1h"
   agent_runs = 8

   [budget.daily]
   iterations = 5

   [executor.agent]
   preset = "claude-code"      # 또는 "codex"

   [[gate]]
   name = "test"
   run = "cargo test"          # 그 레포의 테스트 명령
   timeout = "20m"
   ```

   임무는 `.treadmill/MISSION.md`에 한 문장으로 적는다. base에 이 파일이 있으면 `init --mission`에 준 문장 대신 이것을 쓴다. 백로그(`.treadmill/backlog/`)는 비워 둬도 된다. 계획 에이전트가 첫 항목을 만든다.
3. **확인한다.** `treadmill config check`가 실행기의 최종 명령줄을 보여 준다. 그 명령이 셸에서 손으로도 도는지 본다. 그다음 `treadmill doctor`.
4. **한 바퀴만 돌린다.** `treadmill tick --max-iterations 1`. 다른 터미널에서 `treadmill status`로 어느 단계인지 본다. 이상하면 `treadmill stop`.
5. **결과를 본다.** `runs/i000001/` 아래의 프롬프트와 출력, `report.md`, 넘어온 변경. 그리고 `treadmill status --json`의 `state.budget.total`에서 걸린 시간, 토큰, 비용, 호출 수를 읽는다.

봐 둘 것은 세 가지다. 토큰과 비용이 0이 아닌 값으로 잡히는가(0이면 사용량 추출이 그 CLI 버전의 출력과 맞지 않는 것이다). 에이전트가 권한 질문에 막혀 멈추지 않았는가(`stalled`나 `timed_out`으로 끝난 호출). 한 바퀴에 실제로 든 시간과 비용이 얼마인가. 마지막 값이 예산 기본값의 근거가 된다. 어긋난 점이 있으면 이슈로 남겨 주면 프리셋을 고친다.

## 로컬 모델로 돌리기

에이전트 프로그램 없이, 엔진이 모델 서버에 직접 묻게 할 수 있다. OpenAI의 채팅 API(`/v1/chat/completions`)와 도구 호출을 하는 서버면 된다. Ollama, llama.cpp의 `llama-server`, vLLM, LM Studio가 그렇다. 같은 규격의 클라우드 게이트웨이도 붙는다.

**개발 과정에서는 실제 모델로 돌리지 않았다.** 개발 환경에 모델 서버가 없어서 각 서버의 문서를 보고 만들었고, 모델을 흉내 낸 서버로 시험했다. 그래서 첫 실행은 [실제 에이전트로 돌리기](#실제-에이전트로-돌리기)와 같이 버려도 되는 레포에서, `review` 모드로, 한 바퀴만 한다.

```toml
[executor.local]
preset = "ollama"                        # 또는 "llama-cpp", "vllm". 종류와 그 서버의 기본 주소를 준다
# base_url = "http://127.0.0.1:11434/v1" # 다른 주소에 띄웠으면 적는다
model = "서버가 아는 모델 이름"
context_window = 32768                   # 서버에 올린 크기와 같게
timeout = "60m"
run_allow = ["cargo"]                    # 모델이 띄워도 되는 프로그램. 없으면 파일만 읽고 쓴다

[sandbox]
kind = "bwrap"                           # 모델이 쓴 코드를 돌리므로 가둔다. 아래 "게이트와 실험 가두기"
read_only = ["~/.cargo", "~/.rustup"]
```

순서는 이렇다.

1. **서버를 띄우고 도구 호출이 되는지 본다.** 엔진은 시스템의 `curl`로 묻는다. 없으면 `doctor`가 말한다. 도구 호출을 하도록 학습된 모델이어야 한다. llama.cpp는 `--jinja`를 줘야 도구 호출을 한다. vLLM은 `--enable-auto-tool-choice`와 모델에 맞는 `--tool-call-parser`가 있어야 한다. 컨텍스트 크기는 서버를 띄울 때 정한다. Ollama는 기계의 메모리를 보고 고르고(VRAM 24GiB 아래에서는 4k) `OLLAMA_CONTEXT_LENGTH`로 바꾼다. 지금 값은 `ollama ps`의 CONTEXT 열에 있다. 프리셋이 무엇을 주고 무엇을 당부하는지는 `crates/treadmill-core/presets/`의 파일에 주석으로 있다.
2. **`context_window`를 그 크기로 적는다.** 엔진은 서버가 센 토큰이 이 값의 70%에 닿으면 오래된 도구 출력을 대화에서 뺀다. Ollama는 넘치는 대화를 오류 없이 잘라 내서, 엔진은 이 값으로만 그것을 안다. 적지 않으면 `doctor`가 경고한다.
3. **`treadmill config check`와 `treadmill doctor`.** `doctor`는 서버에 모델 목록을 한 번 묻는다. 서버가 없거나 목록에 그 모델이 없으면 실패로 말한다.
4. **`treadmill tick --max-iterations 1`.** 도는 중에는 `runs/i000001/build/build.1.stderr`에 질문마다 한 줄씩 적힌다. 끝나면 `build.1.stdout`에 대화 전체가 메시지 하나에 JSON 한 줄로 남는다.

알아 둘 것이 있다.

- **모델이 띄운 프로그램은 운영자의 권한으로 돈다.** `run_allow`는 샌드박스가 아니다. `cargo`만 허용해도 빌드 스크립트로 무엇이든 할 수 있으니 `[sandbox]`와 함께 쓴다. 셸은 없다. `cargo test`는 되고 `cargo test | tail`은 안 된다. 허용한 프로그램이 할 수 있는 일은 모델도 시킬 수 있으니 `sh`, `python`, `git`처럼 무엇이든 되는 것은 넣지 않는다. `[sandbox]`를 켜면 이 프로그램들도 가둔 채 돈다.
- **모델이 띄운 프로그램의 환경은 게이트의 것과 따로 정한다.** 기본으로 `PATH`와 `HOME` 같은 기본 변수만 보고 5분 뒤에 멈춘다. 게이트에 `[sandbox] env_allow`로 준 변수(`CARGO_HOME` 같은 것)와 긴 `timeout`은 따라오지 않는다. 게이트는 통과하는데 모델은 빌드를 못 하면, 실행기 표에 `env_allow`와 `run_timeout`을 적는다.
- **작은 모델은 한 바퀴를 못 끝낼 수 있다.** 호출은 `max_turns`(기본 60), `max_tokens`, `timeout` 가운데 먼저 닿는 것에서 끝나고, 제자리를 돌면 한 번 말해 준 뒤 끝낸다. 대화가 컨텍스트를 채워 가면 엔진이 오래된 도구 출력부터 빼고(길이만 적은 표시가 남는다), 더 뺄 것이 없을 때 그 호출이 실패로 끝난다. 모델이 순서를 잃고 헤매면 `instructions = "detailed"`를 써 본다. 기획은 큰 모델에, 빌드는 로컬 모델에 맡기는 식으로 단계마다 실행기를 달리할 수 있다(`[phase.plan] executor = …`).
- **생각하는 모델.** `max_answer_tokens`에는 보이지 않는 생각도 든다. 작게 잡으면 생각만 하다 잘린다. `build.1.stderr`에 `cut off at the limit on one answer`가 보이면 늘리거나 서버에서 생각의 분량을 줄인다. 잘린 답은 모델에게 잘렸다고 알려 주고 다시 묻는다.
- **토큰 상한.** `max_tokens`(기본 200만)는 호출 하나의 새 토큰을 센다. 서버가 캐시된 토큰을 알려 주지 않으면 질문마다 다시 보내는 대화까지 세므로, 레포가 커지면 늘려야 할 수 있다. 하루와 이터레이션의 토큰 예산은 다시 보낸 것까지 모두 센다.
- **느린 서버.** 서버가 `idle_timeout`(기본 10분) 동안 한 바이트도 보내지 않으면 그 질문을 끝내고 다시 묻는다. CPU에서 큰 컨텍스트를 읽는 모델이면 늘린다.
- **서버가 꺼져 있거나 모델이 바뀌었을 때.** 1분쯤 다시 묻고도 답이 없으면 틱이 종료 코드 1로 끝나고 5분 뒤의 틱이 같은 호출을 다시 한다. 만들기의 시도도 차단기의 실패도 쓰지 않으니, 서버를 다시 띄우면 그대로 이어진다. 키가 틀렸거나 그 이름의 모델이 없다는 답도 같다. 답을 받다가 끊기는 일이 한 호출에서 다섯 번 되풀이되면 이터레이션이 실패한다.
- **다른 기계의 서버.** `https://`는 그대로 된다. 평문 `http://`는 이 기계의 주소만 받는다. 자기 네트워크의 다른 기계라면 `allow_plain_http = true`를 적는다. 프롬프트와 코드와 키가 그대로 지나간다는 뜻이다.
- **키.** 키를 받는 서버는 `api_key_env = "변수 이름"`으로 적고, 엔진을 띄우는 환경에 그 변수를 둔다. 설정 파일에 키를 적지 않는다.
- **비용.** 토큰은 서버가 센 대로 기록된다. 비용은 기록되지 않으니 비용 예산은 이 실행기를 세지 못한다. 시간, 호출 수, 토큰 예산은 그대로 듣는다.

실제로 돌려 본 결과(어느 서버와 모델에서 몇 바퀴가 병합됐는지, 어디서 막혔는지)를 이슈로 남겨 주면 기본값과 프롬프트를 그에 맞춰 고친다.

## 게이트와 실험 가두기

에이전트는 무엇이든 쓸 수 있고, 게이트와 실험은 에이전트가 방금 쓴 코드를 돌린다. 기본으로는 셋 다 엔진의 사용자 권한 그대로 돈다. bubblewrap이 있는 기계에서는 가둘 수 있다. 켜면 에이전트, 게이트, 실험이 모두 가둬진다.

```toml
[sandbox]
kind = "bwrap"
# network = "host"                       # 기본은 "deny": 자기만의 루프백뿐
read_only = ["~/.cargo", "~/.rustup"]    # 홈 안에 있지만 읽어야 하는 것
# writable = ["~/.cache/sccache"]        # 작업 트리 말고도 써야 하는 것
# memory_max = "4G"                      # 아래 "쓰는 양에 상한 두기"
# cpu_max = "200%"
# tasks_max = 512
```

가둔 명령에게 보이는 것은 이렇다.

- 파일 시스템 전체가 읽기 전용이다. 쓸 수 있는 곳은 작업 트리, 실험의 결과 디렉터리(`$TREADMILL_OUT`), `writable`에 적은 경로, 그리고 자기만의 빈 `/tmp`다. 작업 트리의 `.git` 파일은 읽기 전용이다.
- 홈 디렉터리, 엔진의 상태 디렉터리, `/run`은 비어 있다. `~/.ssh`도, 저널도, 기계의 소켓도 없다.
- 시스템의 것이 아닌 곳도 비어 있다. 다른 사용자의 홈, 붙인 디스크(`/mnt`, `/media`), `/srv`, `/data`처럼 뿌리에 만든 디렉터리, `/var`의 로그와 백업이다. 도구나 데이터가 그런 곳에 있으면 `read_only = ["/data/tools"]`처럼 적어 돌려준다. `/usr`, `/etc`, `/opt`는 그대로 보인다.
- 기계의 다른 프로세스가 보이지 않고, 네트워크가 없다.
- 명령이 띄운 것은 세션을 옮겨도 명령과 함께 끝난다.

먼저 해 볼 것은 둘이다.

1. **`treadmill doctor`.** bubblewrap이 여기서 도는지 실제로 한 번 가둬 본다. 안 되면 bubblewrap이 한 말을 그대로 보여 준다. 대개 사용자 네임스페이스가 막혀 있다(`sysctl user.max_user_namespaces`, Ubuntu 24.04부터는 `kernel.apparmor_restrict_unprivileged_userns`). `PATH`나 실행기의 명령이 가려지는 곳을 가리키면 그것도 짚는다. 컴파일러가 `~/.cargo/bin`에 있다면 `read_only`에 적어야 게이트가 찾는다.
2. **`treadmill gate run`.** 설정의 `[sandbox]`를 그대로 따르므로, 캠페인을 돌리기 전에 게이트가 가둔 채로 통과하는지 볼 수 있다.

알아 둘 것:

- **에이전트 프로그램은 네트워크에 닿는다.** 자기 서비스를 불러야 해서다. `doctor`가 실행기마다 한 줄로 말한다. 자기 기계의 것만 쓰는 프로그램이면 그 실행기에 `network = "deny"`를 적는다. 부르는 호스트를 알면 목록으로 좁힌다(아래 "닿는 호스트를 목록으로 두기"). 내장 에이전트(`openai-compat`)는 반대로, 모델이 돌려 달라고 한 프로그램에 네트워크가 없다.
- **에이전트 프로그램의 홈은 비어 있다.** 키를 환경 변수로 주는 프로그램은 그대로 된다(`env_allow`). 로그인 정보나 설정을 홈에 두는 프로그램은 그 디렉터리를 실행기에 적는다.

  ```toml
  [executor.cloud]
  preset = "claude-code"
  writable = ["~/.claude"]     # 이 프로그램이 자기 것을 두는 곳. 프로그램의 문서로 확인한다
  ```

  어느 경로가 필요한지는 프로그램과 판에 따라 다르다. 실제 프로그램을 가둔 채 돌려 본 기록은 아직 없다. 처음에는 `treadmill tick --max-iterations 1`로 한 번만 돌려 호출 기록(`runs/…/*.stderr`)을 본다.
- **에이전트가 트리에서 `git`을 쓰지 못한다.** 게이트에서와 같은 이유다.
- **네트워크가 없으면 의존성을 내려받지 못한다.** 미리 받아 둔 것을 `read_only`로 보여 주고 빌드를 오프라인으로 돌리거나(`cargo build --offline` 같은 것), `network = "host"`로 연다.
- **게이트 안에서 `git`은 동작하지 않는다.** 작업 트리의 저장소 본체는 엔진의 상태 디렉터리에 있고 그곳은 보이지 않는다.
- **멈출 때 기다려 주지 않는다.** 타임아웃에 닿은 가둔 명령은 `SIGTERM` 없이 곧바로 끝난다.
- **가둘 수 없게 되면 틱이 곤란으로 끝난다.** 에이전트나 게이트가 실패한 것으로 치지 않는다. 변경도 시도도 그대로 남고, 고친 뒤의 틱이 이어 간다.

### 닿는 호스트를 목록으로 두기

`network = "deny"`로는 의존성을 받지 못하고, `"host"`로는 무엇이든 내보낼 수 있다. 그 사이가 목록이다.

```toml
[sandbox]
kind = "bwrap"
network = "allowlist"                  # 게이트, 실험, 내장 에이전트가 돌리는 프로그램
allow = ["crates.io", "*.crates.io"]   # 포트를 적지 않으면 443과 80

[executor.cloud]
preset = "claude-code"
network = "allowlist"                  # 이 에이전트 프로그램. 적지 않으면 "host"
allow = ["api.anthropic.com"]          # sandbox.allow가 더해지지 않는다
```

- `"crates.io"`는 그 이름만, `"*.crates.io"`는 그 아래의 모든 이름이다(그 이름 자체는 아니다). 뒤에 `:포트`를 붙일 수 있다. 자기 기계의 모델 서버처럼 주소로도 적는다(`"127.0.0.1:11434"`).
- 가둔 명령에게는 네트워크가 없고, 엔진이 띄운 프록시로 가는 길 하나만 있다. 환경에 `HTTPS_PROXY`, `HTTP_PROXY`(소문자 이름도)가 들어간다. **프록시 변수를 따르는 프로그램만 닿는다.** `curl`, `git`, `cargo`, `pip`, `npm`은 따른다. 따르지 않는 프로그램은 `deny`에서처럼 아무 데도 닿지 못한다.
- 목록에 없는 곳은 프록시가 `403`과 함께 `treadmill: <호스트>:<포트> is not on the allowlist of this confinement`라고 답한다. 게이트의 출력에 그 줄이 보이면 그 호스트를 목록에 더할지 정하면 된다.
- 에이전트 프로그램이 어느 호스트를 부르는지는 프로그램의 문서로 확인한다. 실제 프로그램을 목록 아래에서 돌려 본 기록은 아직 없다. 처음에는 `treadmill tick --max-iterations 1`로 한 번만 돌려 호출의 기록에 `403`이 있는지 본다.
- `doctor`가 실행기마다 `reaches only api.anthropic.com`처럼 말한다.
- **허용한 호스트로 무엇을 보내는지는 보지 않는다.** 남의 글을 받아 주는 호스트를 목록에 넣으면 그곳으로 내보낼 수 있다.

### 쓰는 양에 상한 두기

가둔 명령 하나가 쓸 수 있는 메모리, CPU 시간, 태스크 수에 상한을 둘 수 있다. 에이전트, 게이트, 실험이 같은 값을 받고, 명령이 띄운 것까지 합쳐서 센다.

```toml
[sandbox]
kind = "bwrap"
memory_max = "4G"     # 넘으면 커널이 명령 전체를 끝낸다. 스왑으로 밀지 않는다
cpu_max = "200%"      # 프로세서 둘만큼. 넘지 못하게 늦춰질 뿐 끝나지는 않는다
tasks_max = 512       # 프로세스와 스레드를 합친 수. 넘으면 새로 띄우지 못한다
```

- **사용자의 systemd가 필요하다.** 상한은 `systemd-run --user --scope`가 만드는 cgroup이 지킨다. 로그인한 사용자의 터미널과 사용자 유닛에서는 그대로 된다. 로그인하지 않는 사용자로 돌린다면 `loginctl enable-linger <사용자>`로 그 사용자의 systemd를 띄워 두고, 엔진의 환경에 `XDG_RUNTIME_DIR=/run/user/<uid>`를 준다. cgroup v2가 아닌 기계와 systemd가 없는 컨테이너에서는 걸 수 없다.
- **`treadmill doctor`가 실제로 걸어 본다.** scope를 띄우고 그 cgroup이 지키는 값을 읽어서 적은 값과 견준다. scope는 뜨는데 상한이 빠지는 기계가 있어서다(사용자의 systemd가 `cpu` 같은 컨트롤러를 넘겨받지 못한 경우. 그때는 `the bound on processor time is not kept`라고 말한다). 되면 `each confined command is bounded: memory 4 GiB, processor time 200%, 512 tasks`라고 말한다. 안 되면 `systemd-run`이 한 말을 그대로 보여 준다. bubblewrap은 되는데 상한만 안 되는 경우를 가려서 말한다.
- **메모리 상한에는 scope의 `OOMPolicy=`를 아는 systemd가 필요하다.** 253부터이고, RHEL 9 계열의 252에는 업데이트로 들어 있다. 더 오래된 systemd에서는 메모리 상한을 적으면 `doctor`와 틱이 거절한다.
- **`cpu_max`는 `cpu` 컨트롤러를 넘겨받은 사용자에게만 걸린다.** RHEL 9 계열은 사용자의 systemd에 `memory`와 `pids`만 넘긴다. 루트로 `/etc/systemd/system/user@.service.d/delegate.conf`에 `[Service]`와 `Delegate=cpu cpuset io memory pids`를 적고 `systemctl daemon-reload`를 한 뒤, 그 사용자의 세션을 모두 끝내고 다시 로그인한다. `config check`는 파일만 보므로 이것을 알아채지 못한다. `doctor`가 알아챈다.
- **걸 수 없게 되면 틱이 곤란으로 끝난다.** 상한 없이 대신 돌리지 않는다.
- **메모리 상한에 걸린 게이트는 실패한 게이트다.** 커널이 명령 하나에 딸린 프로세스를 한꺼번에 끝내므로, 스크립트가 죽은 프로세스를 못 본 체하고 성공으로 끝날 수 없다. 판정에는 끝난 모양(신호 9)만 남고 "메모리 때문"이라는 말은 없다. 상한을 처음 둘 때는 `treadmill gate run`으로 게이트가 그 안에서 통과하는지 먼저 본다.
- 적지 않은 상한은 걸리지 않는다. 셋 다 적지 않으면 `systemd-run`을 거치지 않는다.
- 디스크에 쓰는 양의 상한은 없다.

## 저널의 사본과 다른 기계에서 이어받기

상태 디렉터리는 기계 한 대에 있다. 그 기계를 잃으면 캠페인이 어디까지 갔는지도 잃는다. 사본을 켜 두면 엔진이 저널을 레포의 브랜치에 올려 두고, 다른 기계가 거기서 이어받을 수 있다. 설계는 [계획서 02](../plan/02-ledger-and-resume.md) 9절에 있다.

### 켜기

레포의 base 브랜치에 있는 `treadmill.toml`에 적는다.

```toml
[ledger]
mirror = "branch"
# mirror_branch = "treadmill/ledger"   # 기본값. 한 레포에서 캠페인 둘이 사본을 두면 이름을 달리한다
```

- 엔진은 **이터레이션 사이에서만** 사본에 쓴다. 틱이 일을 시작할 때, 이터레이션이 끝날 때마다, 틱이 쉬러 갈 때다. 그래서 사본은 언제나 이터레이션의 경계에서 끝난다.
- 쉬는 캠페인(일시정지, 정지, 대기)의 틱과 `pause` 같은 명령은 사본에 쓰지 않는다. 그 기록은 캠페인이 다시 일하는 틱이 올린다.
- `doctor`의 `mirror` 줄이 사본이 어디까지 왔는지 보여 준다.

  ```
  ok    mirror      the branch treadmill/ledger holds all 126 records of the journal
  ```

- 브랜치의 파일은 저널의 파일 그대로다. 꺼내 놓으면 `ledger verify`가 통과한다.
- **켜면 저널을 레포의 독자가 읽는다.** 저널에는 임무, 단계의 결과와 실패 사유, 사용량이 있다. 공개 레포라면 그것을 공개하는 것이다.

### 사본을 올리지 못할 때

원격에 닿지 않거나 푸시가 거절되면 틱은 경고 한 줄을 내고 하던 일을 한다. 종료 코드는 그대로다. 다음에 쓸 때 밀린 것이 한꺼번에 올라간다.

```
treadmill: warning: the journal could not be copied to the branch treadmill/ledger at the remote: …
```

경고가 이어지면 `doctor`로 본다. 브랜치 보호 규칙이 `treadmill/` 아래 브랜치의 생성이나 푸시를 막고 있지 않은지, 같은 이름 아래에 다른 브랜치(`treadmill/ledger/…`)가 있지 않은지 확인한다.

### 다른 기계에서 이어받기

1. **옛 엔진이 다시 돌지 않게 한다.** 그 기계의 타이머를 끈다. 기계가 사라졌다면 넘어간다.
2. 새 기계에서, 빈 상태 디렉터리로 되살린다. `https` 원격이면 `TREADMILL_FORGE_TOKEN`이 환경에 있어야 한다.

   ```
   treadmill --state-dir /var/lib/treadmill/demo ledger restore --repo https://example.com/team/game.git
   ```

3. `treadmill doctor`로 이 기계에서 틱이 돌 수 있는지 본다. 에이전트 프로그램과 토큰은 저널에 없다. 새 기계에 따로 갖춘다.
4. `treadmill resume` 뒤에 틱을 돌린다.

되살아나는 것은 저널뿐이다. 작업 트리, 지난 실행의 출력(`runs/`), 측정 기록, `local` 포지의 변경 기록은 없이 시작한다. 엔진의 판단은 저널에만 기대므로 캠페인은 그대로 간다. 사본에 올라가지 못한 기록도 없다. 잃은 엔진이 이터레이션 한가운데였다면 새 엔진은 그 이터레이션을 같은 번호로 처음부터 다시 한다. 옛 엔진이 올려 둔 그 번호의 브랜치는 새 엔진이 치우고 시작한다.

### 두 곳에서 도는 것을 알아챘을 때

되살린 뒤에 옛 엔진이 살아 있었다면, 그쪽의 다음 틱이 사본이 자기 저널과 다르다는 것을 보고 캠페인을 정지한다. 아무것도 시작하지 않고, 사본에 쓰지 않는다. 종료 코드는 4다.

```
now:  the campaign is halted (fatal error: the branch treadmill/ledger at the remote is not a copy of this journal: it ends at record 128, which this journal does not reach. The campaign was continued somewhere else, or this journal lost its end. Nothing was written to that branch. …)
```

- 캠페인이 이제 다른 상태 디렉터리에서 돈다면, 정지한 쪽을 버린다. 타이머를 끄고 상태 디렉터리를 치운다. `resume`해도 다음 틱이 같은 이유로 다시 정지한다.
- 브랜치가 다른 캠페인의 사본이라면(한 레포의 두 캠페인이 같은 이름을 쓴 경우) `mirror_branch`에 다른 이름을 주고 `resume`한다.
- 이 저널이 끝을 잃은 것이라면(백업에서 되돌린 상태 디렉터리) 이 디렉터리를 치우고 `ledger restore`로 사본에서 되살린다.

검사는 사본에 쓸 때와 틱이 일을 시작할 때 일어난다. 그래서 두 엔진이 동시에 일하고 있었다면 각자 하던 이터레이션 하나까지는 갈 수 있다. 그 이터레이션의 병합은 포지의 병합 규칙이 여느 때처럼 지킨다.

### 저널에 자격 증명이 들어가지 않게

사본은 레포로 나가는 글이다. 엔진은 세 군데에서 막는다([계획서 08](../plan/08-security.md) 6.2절).

- **적기 전에 지운다.** 에이전트나 도구가 실패하며 찍은 글에 토큰 모양의 글이나 엔진이 맡은 값이 있으면, 그 글은 저널에 통째로 `[removed: this text held something shaped like a credential]`로 적힌다. 엔진이 맡은 값은 포지 토큰과, `env_allow`에 적은 변수 가운데 이름에 `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`이 든 것의 값이다(16바이트 이상). 실패 사유가 이 문구로 보일 때, 에이전트와 게이트가 찍은 원래 글은 `runs/` 아래의 출력 파일에 남아 있다. 그 파일은 상태 디렉터리 밖으로 나가지 않는다.
- **올리기 전에 다시 본다.** 그래도 저널에 그런 글이 있으면(이 검사가 생기기 전에 쓰인 저널 같은 경우) 사본에 올리지 않는다. 틱이 경고로 몇 번 기록이 어느 규칙에 걸렸는지 말한다.

  ```
  treadmill: warning: the journal could not be copied to the branch treadmill/ledger at the remote: record 62 of the journal holds something shaped like a credential (github-token), and nothing was pushed. The copy cannot move past that record. …
  ```

  사본은 그 기록을 넘어가지 못한다. 저널은 고칠 수 없기 때문이다. 그 자격 증명을 폐기하고, `mirror = "none"`으로 사본을 끄거나 새 상태 디렉터리에서 새 캠페인을 시작한다. 캠페인 자체는 계속 돈다.
- **주소에 든 자격 증명은 받지 않는다**([attach](#attach)).

형식이 없고 엔진이 맡지도 않은 비밀은 알아보지 못한다. 에이전트에게 넘기는 비밀은 이름에 위의 말이 든 변수에 담아 `env_allow`로 넘겨야 엔진이 그 값을 안다.

## 타이머로 굴리기

캠페인을 계속 굴리는 방법은 `tick`을 타이머에 거는 것이다. 타이머가 둘 필요하다. 하나는 엔진을 깨우고, 하나는 엔진이 조용하지 않은지 본다. 둘을 따로 두는 것은 깨우는 타이머가 죽었을 때 알려 줄 것이 있어야 하기 때문이다.

레포의 `packaging/systemd/`에 유닛 파일이 있다. 캠페인 이름을 `@` 뒤에 적는 틀 유닛이다.

| 파일 | 하는 일 |
|---|---|
| `treadmill@.service` | 틱 하나. 캠페인 이름을 `TREADMILL_CAMPAIGN`으로 넘긴다 |
| `treadmill@.timer` | 2분마다 위 서비스를 띄운다 |
| `treadmill-run@.service` | 상주하는 엔진. 위 둘 대신 쓴다 |
| `treadmill-run-all.service` | 캠페인 전부를 맡는 상주 엔진 하나. 위 셋 대신 쓴다 |
| `treadmill-watchdog@.service` | `treadmill watchdog` 한 번. 알릴 것이 있으면 실패(종료 코드 7)한다 |
| `treadmill-watchdog@.timer` | 15분마다 위 서비스를 띄운다 |

이 유닛들은 `systemd-analyze verify`로 문법을 확인했고, 부르는 명령은 시험이 같은 환경 변수로 돌려 본다. **실제 systemd 아래에서 돌려 본 것은 아니다.** 처음 걸 때는 `systemctl status`와 `journalctl -u`로 한두 바퀴를 지켜보기 바란다.

### 개인 PC에서 (사용자 서비스)

자기 계정으로 돌린다. 에이전트 CLI의 로그인과 로컬 LLM 서버를 그대로 쓴다. 상태는 `~/.local/state/treadmill/<이름>`이다.

```
mkdir -p ~/.config/systemd/user ~/.config/treadmill
cp packaging/systemd/user/* ~/.config/systemd/user/
systemctl --user daemon-reload

treadmill init --campaign demo --mission "…" --repo <레포 주소>
treadmill doctor --campaign demo

systemctl --user enable --now treadmill@demo.timer treadmill-watchdog@demo.timer
loginctl enable-linger "$USER"     # 로그아웃해도 계속 돌게
```

- **바이너리 위치.** 유닛은 `/usr/bin/treadmill`을 부른다. 다른 곳에 있으면 `systemctl --user edit treadmill@.service`로 `ExecStart=`를 비운 뒤 다시 적는다(감시 유닛도 같다).
- **환경.** 사용자 서비스는 셸의 `PATH`를 물려받지 않는다. 에이전트 CLI가 `~/.local/bin` 같은 곳에 있으면 `~/.config/treadmill/demo.env`에 `PATH=…`를 적는다. 포지 토큰(`TREADMILL_FORGE_TOKEN=…`)도 그 파일에 두고 `chmod 600` 한다. 파일이 없어도 유닛은 돈다.

### 서버에서 (시스템 서비스)

전용 사용자 `treadmill`로 돌린다. 상태는 `/var/lib/treadmill/<이름>`이다(systemd의 `StateDirectory=`). [RPM이나 DEB](#rpm과-deb)로 설치했다면 아래의 처음 네 줄은 이미 돼 있다. 손으로 할 때는 파일을 복사하고, 사용자와 디렉터리는 systemd가 그 파일을 보고 만든다.

```
cp packaging/sysusers/treadmill.conf /etc/sysusers.d/ && systemd-sysusers treadmill.conf
cp packaging/tmpfiles/treadmill.conf /etc/tmpfiles.d/ && systemd-tmpfiles --create treadmill.conf
cp packaging/systemd/system/* /etc/systemd/system/
systemctl daemon-reload

# 캠페인은 그 사용자로, 그 디렉터리에 만든다.
sudo -u treadmill env STATE_DIRECTORY=/var/lib/treadmill \
    treadmill init --campaign demo --mission "…" --repo <레포 주소>

systemctl enable --now treadmill@demo.timer treadmill-watchdog@demo.timer
```

- **환경.** `/etc/treadmill/demo.env`(root만 읽게 `chmod 600`)에 `TREADMILL_FORGE_TOKEN=…`과 필요한 `PATH=…`를 적는다.
- **홈 디렉터리.** 유닛에 `ProtectHome=yes`가 있어서 `/home` 아래는 보이지 않는다. `treadmill` 사용자의 홈을 `/var/lib/treadmill`로 두는 것은 그래서다. 에이전트 CLI의 설정과 로그인도 그 아래에 있어야 한다.
- **강화 옵션.** `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`를 걸었다. 에이전트나 게이트가 이 때문에 못 하는 일이 있으면 드롭인으로 푼다. 샌드박스와의 조합은 아직 확인하지 않았다(M6).

### 상주하는 엔진으로

타이머 대신 `treadmill-run@.service`를 쓴다. 감시 타이머는 그대로 둔다.

```
systemctl --user disable --now treadmill@demo.timer        # 켜 두었다면
systemctl --user enable --now treadmill-run@demo.service treadmill-watchdog@demo.timer
systemctl --user status treadmill-run@demo.service         # Status: 줄에 캠페인의 지금 상태
```

시스템 서비스면 `--user`를 뺀다. 환경 파일과 바이너리 위치는 타이머 방식과 같다.

- 유닛은 `Type=notify`, `WatchdogSec=2min`, `Restart=on-failure`다. 엔진이 죽거나 2분 동안 살아 있다는 말이 없으면 systemd가 30초 뒤에 다시 띄운다. 종료 코드 2, 3, 6은 다시 띄워도 같으므로 다시 띄우지 않는다.
- 기록이 오래 없는 엔진까지 다시 띄우게 하려면 드롭인으로 `--stall-limit`을 준다(유닛 파일 머리의 주석에 예가 있다).
- 캠페인이 여럿이고 같은 토큰을 써도 되면 `treadmill-run-all.service` 하나로 모두 굴릴 수 있다. 환경 파일은 `run-all.env`다. 감시 타이머는 캠페인마다 그대로 둔다. 캠페인을 새로 만들면 `systemctl --user restart treadmill-run-all.service`를 한다. 나눠 쓰는 것이 무엇인지는 [run](#run)에 있다.
- 어느 쪽을 고르나. 타이머 방식은 프로세스가 남지 않아 단순하고, 바이너리를 바꾸면 다음 틱부터 새것이 돈다. 상주 방식은 CI 결과 같은 짧은 대기에 더 빨리 반응하고 `systemctl status`에 상태가 보인다. 잘 모르겠으면 타이머 방식을 쓴다.

### 웹훅으로 알림 받기

캠페인의 환경 파일(`~/.config/treadmill/demo.env` 또는 `/etc/treadmill/demo.env`)에 주소를 적는다. 그것으로 끝이다. 유닛의 틱과 감시가 그 파일을 읽는다.

```
TREADMILL_WEBHOOK_URL=https://hooks.example.com/services/…
```

- **주소는 비밀이다.** 주소만 알면 그 채널에 글을 쓸 수 있다. 그래서 `treadmill.toml`이 아니라 기계의 환경에 두고, 파일은 `chmod 600` 한다. 엔진은 주소를 출력에도 오류에도 원장에도 적지 않는다. `https://`로 시작해야 한다.
- **무엇이 오나.** 사람이 봐야 하는 순간만 온다.

| `kind` | 언제 | 누가 보내나 |
|---|---|---|
| `halted` | 엔진이 캠페인을 세웠다 | 틱 |
| `stalled` | 병합이 이어지는데 래칫 지표가 나아지지 않는다. 캠페인은 계속 돈다 | 틱 |
| `escalated` | 변경을 사람에게 넘겼다 | 틱 |
| `reverted` | 병합이 base를 깨서 되돌렸다 | 틱 |
| `broken` | base가 깨진 채 남았다 | 틱 |
| `deadman` | 감시가 알릴 것을 찾았다 | `watchdog --notify` |
| `recovered` | 알렸던 문제가 사라졌다 | `watchdog --notify` |

- **본문.** JSON 하나다. `text`가 있어서 Slack 같은 서비스의 수신 웹훅에 그대로 쓸 수 있다. `at`은 그 일이 원장에 기록된 시각이다. 보낸 시각이 아니다.

```json
{
  "text": "[treadmill demo] Iteration 12 is left to a person: its change waits to be merged or turned down.",
  "source": "treadmill",
  "campaign": "demo",
  "kind": "escalated",
  "iter": 12,
  "at": "2026-12-24T07:30:00.000000Z"
}
```

- **틱의 알림은 한 번이다.** 닿지 않으면 틱의 출력에 `warning: the webhook answered 500 …` 한 줄이 남고 일은 그대로 간다. 정지는 감시가 이어서 알리므로 놓치지 않는다.
- 터미널에서 `tick`이나 `run`을 직접 돌릴 때도 그 변수가 환경에 있으면 보낸다.

### 다른 방법으로 알림 걸기

`treadmill-watchdog@.service`가 실패하면 알릴 것이 있는 것이다. 웹훅을 쓰지 않거나 메일 같은 다른 수단을 쓰려면 systemd의 `OnFailure=`에 자기 알림 유닛을 건다.

```
systemctl edit treadmill-watchdog@.service      # 사용자 서비스면 --user
```

```ini
[Unit]
OnFailure=my-alert@%i.service
```

`my-alert@.service`는 직접 쓴다. 메일을 보내든 메신저 웹훅을 부르든 한 줄짜리 `Type=oneshot`이면 된다. 사유는 `journalctl -u treadmill-watchdog@demo.service -n 5`에 있다. 조건이 이어지는 동안은 15분마다 다시 실패하므로, 알림이 너무 잦으면 감시 타이머의 주기를 늘린다.

기한은 감시 유닛의 `ExecStart`에 옵션으로 준다(유닛 파일 머리의 주석에 예가 있다).

### 무엇을 보나

```
systemctl list-timers 'treadmill*'              # 다음에 깨어날 시각
journalctl -u treadmill@demo.service -f         # 틱의 출력
journalctl -u 'treadmill*' -p warning           # 경고와 실패만
treadmill status --campaign demo                # 지금 무엇을 하나
treadmill history --campaign demo               # 이터레이션마다 한 줄
treadmill report --campaign demo --since 24h    # 하루의 합계
```

- **저널의 수준.** 표준 오류가 systemd 저널로 가는 스트림이면(systemd가 `JOURNAL_STREAM`으로 알려 준다) 엔진이 줄마다 수준을 붙인다. 경고는 `warning`, 명령이나 틱의 실패는 `err`, 나머지는 `info`다. 그래서 `journalctl -p warning`이 사람이 볼 것만 고른다. 터미널, 파이프, 파일로 갈 때는 아무것도 붙이지 않는다.

- 틱의 종료 코드 1(나중에 다시 함)과 4(정지)는 유닛의 실패로 치지 않게 해 두었다(`SuccessExitStatus=1 4`). `systemctl --failed`에 `treadmill@demo.service`가 보이면 설정을 읽지 못했거나 원장에 문제가 있는 것이다.
- 틱 하나는 일이 있는 동안 계속 돈다. 타이머는 그동안 새 틱을 띄우지 않는다. 띄워도 뒤의 틱은 바로 끝난다.
- 캠페인을 쉬게 하려면 타이머를 끄지 말고 `treadmill pause`를 쓴다. 타이머를 끄면 감시가 조용하다고 알린다.

### 오래 굴릴 때 디스크

상태 디렉터리에서 캠페인이 길어질수록 느는 것과 엔진이 하는 일이다.

| 자리 | 무엇 | 엔진이 하는 일 |
|---|---|---|
| `ledger/` | 저널. 일어난 일의 전부다 | 지우지 않는다. 가짜 에이전트로 이터레이션 하나에 20KB쯤이다 |
| `repo/` | 엔진의 git 저장소 | 팩 밖의 객체가 2000개를 넘으면 이터레이션 끝에 한 팩으로 묶는다. 버리는 객체는 없다 |
| `runs/` | 이터레이션마다의 프롬프트, 에이전트 출력, 보고 | 최근 `loop.run_files_kept`(기본 500)개 이터레이션의 것만 남긴다. 0이면 모두 남긴다 |
| `worktrees/` | 지금 이터레이션의 작업 트리 | 이터레이션이 끝나면 지운다 |
| `forge/` | `local` 포지의 변경 기록 | 지우지 않는다. 변경 하나에 파일 하나다. `github` 포지에는 없다 |

- `runs/`의 파일은 사람이 실패를 들여다볼 때 쓰는 것이다. 지워져도 `history`, `report`, `status`는 저널에서 읽으므로 그대로다. 레포에 커밋되는 `.treadmill/iterations/`의 계획과 보고도 그대로다.
- 엔진이 이름 붙인 디렉터리(`i000007` 꼴)만 지운다. `runs/`에 사람이 둔 것은 건드리지 않는다.
- 정리는 이터레이션의 마지막 스텝(`feedback.cleanup`)에서 한다. 실패해도 이터레이션의 결과는 바뀌지 않고, 다음 이터레이션 끝에 다시 한다.

엔진이 오래 돌아도 메모리나 열린 파일이 늘지 않는지는 `scripts/soak.sh`로 본다. 가짜 에이전트로 캠페인을 굴리면서 엔진 프로세스와 상태 디렉터리를 주기마다 재고, 끝에 판정을 낸다.

```
cargo build --release
scripts/soak.sh --mode run   --for 86400 --every 60 --kill-every 3600 --dir /var/tmp/soak-run
scripts/soak.sh --mode timer --for 86400 --every 60 --kill-every 3600 --dir /var/tmp/soak-timer
```

- `--mode run`은 상주하는 엔진 하나를, `--mode timer`는 틱을 거듭 부르는 방식을 굴린다. `--kill-every`는 그 간격으로 엔진을 `SIGKILL`로 죽인다(0이면 죽이지 않는다).
- 잰 값은 `<dir>/soak.csv`에 쌓인다. 판정은 처음 3분의 1과 마지막 3분의 1의 중앙값을 견준다. 메모리가 20%와 4MiB 넘게 늘었거나, 열린 파일이 둘 넘게 늘었거나, 캠페인이 나아가지 않았거나, `ledger verify`가 실패했거나, 엔진이 띄운 프로세스가 남았으면 종료 코드 1이다.
- 디스크는 판정하지 않고 보여 주기만 한다. 저널은 늘어야 맞다.

### 레인을 몇 개 둘까

`loop.lanes`는 동시에 열어 둘 이터레이션의 수다(기본 1). base의 `treadmill.toml`에 적는다.

```
[loop]
lanes = 3
```

만들기와 실험은 레인마다 함께 돌고, 기획과 피드백(돌아보기, 마지막 판정, 병합)은 한 번에 한 레인만 한다. 그래서 **피드백이 쉬지 않게 되는 수가 끝이다.** 그 위로는 레인이 줄에서 기다리기만 한다.

> 도움이 되는 레인 수의 끝 ≈ 이터레이션 하나에 걸리는 시간 ÷ 피드백 단계에 걸리는 시간

두 시간은 `treadmill history <번호>`에서 단계마다 볼 수 있다. 레인이 여럿이면 피드백에서 게이트를 한 번 더 돌리므로, 나누는 수에 게이트 시간을 더한다. 게이트가 긴 레포는 끝이 일찍 온다. 그 전에 먼저 닿기 쉬운 것이 셋 있다.

- **요금제의 한도와 GPU.** 에이전트가 레인 수만큼 함께 돈다. 실행기의 `max_concurrent`로 따로 묶을 수 있다.
- **CPU와 메모리.** 게이트와 실험도 함께 돈다. 게이트 하나가 코어를 다 쓰는 빌드면 레인을 늘려도 서로 느려진다.
- **시간을 재는 지표.** 옆 레인 때문에 흔들린다. 그런 지표로 판정하는 캠페인은 레인을 하나로 둔다.

잴 때는 `scripts/throughput.sh`를 쓴다. 엔진과 git과 레인은 진짜이고 에이전트만 정한 시간만큼 자는 대역이다. 자기 레포의 비율을 넣어 보면 어디서 멈추는지 알 수 있다.

```
cargo build --release
scripts/throughput.sh --lanes "1 2 4" --plan 8 --build 60 --feedback 8 --gate 4
```

개발 중에 잰 값은 [09](../plan/09-testing.md)의 4.27.4절에 있다. 에이전트가 느려지거나 한도에 걸리는 것은 들어 있지 않으니 상한으로 읽는다.

### cron으로

systemd가 없으면 cron으로 같은 구성을 한다. 감시의 종료 코드를 받아 알리는 것은 직접 잇는다.

```
*/2  * * * *  treadmill tick --campaign demo >>"$HOME/treadmill-demo.log" 2>&1
*/15 * * * *  treadmill watchdog --campaign demo || <알림 명령>
```

## 종료 코드

| 코드 | 뜻 |
|---|---|
| 0 | 성공. `gate run`에서는 필수 게이트가 모두 통과. `experiment run`에서는 판정에 쓰는 지표가 모두 값을 얻었고 범위 안. `tick`에서는 캠페인이 쉴 자리에 닿았거나 다른 틱이 일하는 중 |
| 1 | 그 밖의 실패(입출력 오류 등). `gate run`에서는 게이트가 통과하지 못했거나 중간에 멈춤. `experiment run`에서는 지표에 값이 없거나 범위 밖이거나 중간에 멈춤. `tick`에서는 스텝이 실패했고 나중에 다시 함. `doctor`에서는 점검이 실패 |
| 2 | 사용법, 환경, 설정이 잘못됨. 설정 파일이 없거나 받아들일 수 없는 경우 포함 |
| 3 | 원장이 손상됐거나, 기록이 사라졌거나, 더 새 버전이 필요함 |
| 4 | `tick`: 캠페인이 정지(halted)돼 있고 `resume`을 기다림. 저널의 사본이 이 저널과 갈라진 경우 포함 |
| 5 | 다른 treadmill 프로세스가 캠페인을 쓰는 중 |
| 6 | 캠페인의 상태가 그 명령을 허용하지 않음. 레포에 붙지 않은 캠페인의 `tick`, 받아들일 수 없는 사본에서의 `ledger restore` 포함 |
| 7 | `watchdog`: 캠페인을 사람이 봐야 함. 정지됐거나 너무 오래 조용함 |

타이머로 틱을 돌릴 때 알림은 틱이 아니라 `watchdog`의 7에 건다([타이머로 굴리기](#타이머로-굴리기)). 틱의 1은 대개 저절로 풀린다(원격이나 GitHub에 닿지 않음 같은 것). 저절로 풀리지 않는 1도 있다. 포지의 토큰이 없거나 거절된 경우다. 틱의 출력이 그렇게 말하고, 오래가면 `watchdog`이 조용하다고 알린다. 4는 사람이 원인을 보고 `resume`해야 풀리고, `watchdog`이 바로 알린다.

## 원장에 문제가 생겼을 때

엔진은 세 경우를 구분한다. 구분 기준과 근거는 [계획서 02](../plan/02-ledger-and-resume.md)에 있다.

**미완성 기록(찢긴 꼬리).** 기록을 쓰는 도중에 프로세스가 죽으면 마지막 세그먼트 끝에 줄바꿈 없는 조각이 남는다. 손상이 아니다. 그 기록은 확인 응답이 나간 적이 없다. `status`는 경고만 하고, 다음에 쓰는 명령이 조각을 잘라 `torn-<순번>.bin`으로 보관한 뒤 `ledger.repaired`를 기록하고 계속한다. 사람이 할 일은 없다.

**손상.** 확인된 기록의 바이트가 바뀌었거나, 기록이 중간에서 빠졌거나, 세그먼트가 없어졌다. 모든 명령이 종료 코드 3으로 멈추고 파일과 위치를 알려 준다. 아무것도 고치지 않는다. 백업에서 `ledger/` 디렉터리를 복원한다. 캠페인이 레포에 저널의 사본을 두고 있었다면, 상태 디렉터리를 치우고 `ledger restore`로 되살릴 수 있다([저널의 사본과 다른 기계에서 이어받기](#저널의-사본과-다른-기계에서-이어받기)).

**유실.** 저널 자체는 멀쩡한데 상태 사본이 기억하는 기록보다 일찍 끝난다. 파일이 잘렸거나 옛 사본으로 되돌려진 경우다. 읽기는 되고(`status`가 경고한다) 쓰기는 종료 코드 3으로 거절한다. 복원할 수 있으면 복원하고, 없으면 `ledger accept-loss --confirm`으로 받아들인다. 엔진의 스텝은 바깥 세계를 먼저 확인하고 적용하도록 설계되므로, 받아들인 뒤에도 같은 PR을 두 번 만드는 일은 없어야 한다.

`state.json`이 깨져서 읽을 수 없으면 쓰는 명령이 종료 코드 3으로 멈춘다. 이 파일은 저널에서 다시 만들 수 있으므로 지워도 된다. 다만 지우면 그 한 번은 유실 검사를 건너뛴다.

# 10. 패키징과 릴리즈

목표는 "상용 릴리즈가 가능한 오픈소스"다. 받는 사람이 출처를 확인할 수 있고, 한 줄로 설치되며, 서비스로 등록되고, 업그레이드해도 원장이 이어져야 한다.

## 1. 지원 대상

| 등급 | 대상 | 보장 |
|---|---|---|
| 1 | x86_64 Linux: RHEL 9·10과 호환 배포판(Rocky, Alma), Fedora 현행 | 릴리즈마다 설치와 통합 테스트 |
| 2 | aarch64 Linux(같은 배포판), RHEL 8 호환, Ubuntu LTS, Debian 안정판 | 빌드와 기본 테스트 |
| 3 | 그 외 Linux | 정적 바이너리 제공. 동작 보장은 없음 |

Windows와 macOS는 1.0 이후에 검토한다. 프로세스 그룹, `flock`, cgroup, systemd에 기대는 부분을 추상화해야 한다.

## 2. 산출물

| 산출물 | 내용 | 용도 |
|---|---|---|
| 정적 바이너리 | `x86_64`·`aarch64` musl 타깃, 압축 묶음 | 어떤 Linux든. RHEL 8 포함 |
| RPM | 바이너리, systemd 유닛, 설정 예시, man 페이지, 자동 완성 | RHEL 계열, Fedora |
| DEB | 같은 내용 | Debian 계열 |
| 컨테이너 이미지 | 최소 기반 이미지에 바이너리와 git | 컨테이너 운용 |
| 소스 | crates.io 게시(이름은 [13](13-open-decisions.md) 참고) | `cargo install` |

RPM은 두 경로로 낸다. 릴리즈 페이지의 파일과 COPR 저장소(`dnf copr enable` 후 `dnf install`). Fedora 공식 저장소 등재는 1.0 이후 과제다. 등재에는 의존 크레이트 각각의 패키징이 필요하다.

### RPM의 내용

```
/usr/bin/treadmill
/usr/lib/systemd/system/treadmill@.service         # 시스템 서비스(캠페인별 인스턴스)
/usr/lib/systemd/system/treadmill@.timer
/usr/lib/systemd/system/treadmill-run@.service     # 상주하는 엔진(타이머 대신)
/usr/lib/systemd/system/treadmill-run-all.service  # 캠페인 전부를 맡는 엔진 하나
/usr/lib/systemd/system/treadmill-watchdog@.service
/usr/lib/systemd/system/treadmill-watchdog@.timer
/usr/lib/systemd/user/treadmill@.service           # 사용자 서비스(개인 PC용)
/usr/lib/systemd/user/treadmill@.timer
/usr/lib/systemd/user/treadmill-run@.service
/usr/lib/systemd/user/treadmill-run-all.service
/usr/lib/systemd/user/treadmill-watchdog@.service
/usr/lib/systemd/user/treadmill-watchdog@.timer
/usr/lib/sysusers.d/treadmill.conf                 # 전용 사용자
/usr/lib/tmpfiles.d/treadmill.conf
/etc/treadmill/                                    # 캠페인 등록 파일
/usr/share/doc/treadmill/                          # 설정 예시, 문서
/usr/share/man/man1/treadmill*.1.gz
/usr/share/bash-completion/, zsh, fish 자동 완성
```

상태는 `/var/lib/treadmill/<캠페인>/`에 둔다(systemd `StateDirectory=`).

유닛 파일 열 개는 레포의 `packaging/systemd/system/`과 `packaging/systemd/user/`에 있다(M4 1부와 2부). RPM과 DEB는 `packaging/packages.sh`가 묶음에서 만들고(M8 2부), 패키지 없이 쓰려면 손으로 복사한다([CLI 안내](../guide/cli.md#타이머로-굴리기)). `treadmill` 사용자와 `/etc/treadmill/`, `/var/lib/treadmill/`을 만드는 파일은 `packaging/sysusers/`와 `packaging/tmpfiles/`에 있다(M8 1부).

### systemd 유닛의 강화 옵션

```ini
[Service]
User=treadmill
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
StateDirectory=treadmill
ReadWritePaths=/var/lib/treadmill
KillMode=control-group
LoadCredential=forge-token:/etc/treadmill/credentials/%i.token
```

샌드박스(bubblewrap, 루트 없는 podman)가 사용자 네임스페이스를 쓰므로, 그와 충돌하는 강화 옵션은 M6에서 실제 RHEL로 조합을 검증한 뒤 확정한다. 개인 PC에서는 사용자 서비스(`systemctl --user`)가 더 간단하다. 사용자의 도구 체인과 로컬 LLM 서버를 그대로 쓸 수 있다.

## 3. 빌드

- **재현 가능한 빌드.** `Cargo.lock`을 커밋하고 `--locked`로 빌드한다. `packaging/build.sh`가 파일 시각을 커밋의 시각으로 맞추고 이 기계의 경로를 바이너리에서 지운다. 같은 커밋과 같은 도구 체인이면 묶음이 바이트까지 같다(M8 1부). 빌드 환경(도구 체인 버전)을 릴리즈 노트에 적는다.
- **정적 링크.** 바이너리에 TLS 구현을 넣지 않는다. HTTP는 시스템의 curl이 보낸다([01](01-architecture.md) 9.1절). git과 curl은 런타임 의존으로 남는다(RPM의 `Requires: git, curl`). curl은 `github` 포지를 쓸 때만 필요하다.
- **최소 Rust 버전.** `rust-version`으로 선언하고 CI에서 그 버전으로 빌드한다. 올릴 때는 부 버전 릴리즈에서 하고 변경 기록에 적는다. 현재 1.89다(에디션 2024와 표준 라이브러리의 파일 락).
- **기능 플래그.** 기본 기능만으로 모든 문서의 기능이 동작한다. 선택 기능은 최소화한다.

## 4. 릴리즈 절차

태그 `vX.Y.Z`를 밀면 자동화가 다음을 한다.

1. 전체 CI와 긴 시뮬레이션
2. 대상별 빌드, 패키지 생성
3. 설치 테스트: 깨끗한 컨테이너에 RPM을 설치하고 `treadmill doctor`와 `local` 포지 캠페인 한 바퀴
4. 체크섬 파일, 서명, SBOM, 출처 증명 생성
5. 릴리즈 페이지 초안 만들기. 공개는 소유자가 초안을 읽고 누른다
6. 변경 기록에서 릴리즈 노트 생성

1~6은 `.github/workflows/release.yml`이 한다(M8 3부). COPR, crates.io, 컨테이너 이미지의 게시는 아직 넣지 않았다. 워크플로를 손으로 띄우면(`Run workflow`) 릴리즈를 만들지 않는 예행이 된다.

| 항목 | 수단 |
|---|---|
| 체크섬 | `SHA256SUMS` |
| 서명 | 키 없는 서명(sigstore) 또는 오프라인 키. RPM은 GPG 서명. [13](13-open-decisions.md) 참고 |
| SBOM | CycloneDX 형식 |
| 출처 증명 | GitHub의 산출물 증명(`gh attestation verify`). SLSA 빌드 수준 2에 해당한다. 수준 3은 빌드를 재사용 워크플로로 떼어 내야 한다 |

사람이 하는 일은 넷이다. `Cargo.toml`의 버전과 `CHANGELOG.md`의 그 버전 절을 고친 PR을 병합하고, 태그를 밀고, 초안을 읽고, 공개를 누른다. 태그와 `Cargo.toml`의 버전이 다르거나 변경 기록에 그 버전이 없으면 워크플로가 처음에 멈춘다.

## 5. 버전 정책

- 유의적 버전을 따른다. 1.0 전에는 부 버전이 호환을 깰 수 있고, 깨지는 변경은 변경 기록에 표시한다.
- 호환성을 약속하는 대상은 넷이다.

| 대상 | 약속(1.0 이후) |
|---|---|
| CLI | 명령과 옵션, 종료 코드, `--json` 출력의 필드 |
| 설정 파일 | `version = 1` 스키마. 필드 추가는 부 버전, 제거는 주 버전 |
| 원장 형식 | 옛 원장을 항상 읽는다. 쓰기 형식이 바뀌면 이전 명령을 제공 |
| 대상 레포의 파일 형식 | 백로그 머리말, `plan.json`, 지표 파일 |

- 라이브러리 크레이트의 Rust API는 1.0에서도 안정 대상에서 뺀다. 내부 구현용이다. 필요가 확인되면 이후에 안정화한다.
- 업그레이드 테스트: 직전 부 버전으로 만든 상태 디렉터리를 새 버전이 이어받는 것을 릴리즈 전 테스트에 넣는다. 릴리즈 워크플로의 `upgrade` 작업이 `scripts/upgrade.sh`로 한다(M9 3부). 앞 태그가 없는 첫 출시에서는 M8이 끝난 커밋의 엔진을 옛 버전으로 쓴다.

## 6. 문서

| 문서 | 독자 | 위치 |
|---|---|---|
| README | 처음 보는 사람. 5분 안에 `local` 포지로 한 바퀴 | 저장소 루트. 한국어와 영어 |
| 사용 안내 | 캠페인을 꾸리는 사람 | `docs/guide/` |
| 운영 안내 | 서비스로 돌리는 사람. systemd, RHEL, 로그, 백업 | `docs/ops/` |
| 설정 참조 | | 스키마에서 생성 |
| 보안 문서 | 위협 모델, 안전한 구성, 신고 절차 | `docs/security/`, `SECURITY.md` |
| 설계 문서 | 기여자 | `docs/plan/`(이 계획서가 설계 문서로 바뀜) |
| man 페이지, 자동 완성 | | CLI 정의에서 생성 |
| 변경 기록 | | `CHANGELOG.md` |

문서의 예제 명령은 CI에서 실제로 실행해 썩지 않게 한다.

## 7. 프로젝트 운영 문서

| 파일 | 내용 |
|---|---|
| `LICENSE-MIT`, `LICENSE-APACHE` | `MIT OR Apache-2.0`([13](13-open-decisions.md) D1) |
| `CONTRIBUTING.md` | 개발 환경, 커밋·PR 규칙, 테스트 요구, 클린룸 원칙 |
| `CODE_OF_CONDUCT.md` | 행동 강령 |
| `SECURITY.md` | 취약점 신고 |
| `GOVERNANCE.md` | 의사 결정 방식(1인 유지에서 시작) |
| 이슈·PR 틀 | 버그 신고에 `treadmill doctor` 출력과 원장 검증 결과를 요구 |

### 클린룸 원칙 (기여 규칙에 명시)

- 다른 프로젝트의 코드를 복사하거나 번역하지 않는다. 라이선스가 허용하더라도 하지 않는다.
- 개념, 알고리즘, 공개 문서의 동작 설명은 참고할 수 있다. 참고한 출처는 설계 문서에 적는다.
- 외부 도구의 소스 코드를 읽고 같은 기능을 구현하는 사람은 그 사실을 PR에 밝힌다.
- 의존성으로 가져다 쓰는 것은 복사가 아니다. 라이선스 검사를 통과한 것만 추가한다.

## 8. 1.0 출시 기준

전부 만족해야 1.0이다.

1. M0부터 M9까지의 완료 기준 충족
2. 실제 에이전트로 7일 연속 무인 운전. 원장 손상 없음, 계획하지 않은 수동 개입 없음
3. 충돌 주입 테스트 전 지점 통과, 긴 시뮬레이션 100만 이터레이션 무결
4. 외부 시각의 보안 검토 완료, 높음 이상 지적 사항 해소
5. 등급 1 대상 전부에서 설치 테스트 통과
6. 0.x에서 만든 원장을 이어받는 업그레이드 테스트 통과
7. 문서 목록 전부 작성, 예제 명령 CI 검증
8. 알려진 데이터 손실 버그 0건

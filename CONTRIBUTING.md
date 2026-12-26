# 기여하기

버그 신고, 실제 환경에서 돌려 본 기록, 문서의 틀린 곳을 알려 주는 것이 지금 가장 도움이 됩니다. *Issues and pull requests in English are welcome.*

> **코드 기여는 아직 병합하지 않습니다.** 기여 동의 방식(DCO 서명 줄을 요구할지)을 정하지 않았습니다([열린 결정 D7](docs/plan/13-open-decisions.md)). 정해지면 이 문단을 지웁니다. 그 전에도 이슈와 제안은 받습니다.

보안 문제는 이슈가 아니라 [SECURITY.md](SECURITY.md)의 방법으로 알려 주세요.

## 개발 환경

Linux, Rust 1.89 이상, git 2.34 이상, curl. 샌드박스의 시험에는 bubblewrap이 필요합니다.

```
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
TREADMILL_REQUIRE_BWRAP=1 cargo test --workspace --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --locked
cargo deny --workspace --locked check
```

- `TREADMILL_REQUIRE_BWRAP=1`이 없으면 bubblewrap이 없는 기계에서 샌드박스 시험이 건너뛴 채 통과합니다.
- 린트와 형식은 CI가 정한 판(`.github/workflows/ci.yml`의 `LINT_TOOLCHAIN`)을 따릅니다. 시험은 최신 안정판과 1.89 둘 다에서 돕니다.
- 시험은 모델도 토큰도 쓰지 않습니다. 가짜 에이전트는 [tests/agents](tests/agents/README.md)에 있습니다.

## 어디를 고치나

크레이트의 경계와 규칙은 [아키텍처](docs/plan/01-architecture.md)에 있습니다. 결정은 `treadmill-core`에 입출력 없이 두고, 바깥과 닿는 일은 각 크레이트가 맡습니다.

- 동작을 바꾸면 그 동작을 설명하는 문서(`docs/guide`, `docs/plan`)를 같은 PR에서 고칩니다.
- 결함을 고치면 고치기 전에 실패하는 시험을 함께 넣습니다. 시험을 끄거나 느슨하게 해서 통과시키지 않습니다.
- `unsafe`는 쓰지 않습니다.
- 의존성은 꼭 필요할 때만 더하고 PR에 이유를 적습니다. 라이선스는 `deny.toml`의 목록 안이어야 합니다.
- 상태를 접는 방식이나 모양을 바꾸면 `STATE_VERSION`을 올립니다. 옛 저널은 언제나 읽혀야 합니다.

## 커밋과 PR

- 코드의 이름, 주석, CLI 메시지는 영어, 문서와 커밋과 PR은 한국어로 씁니다. 영어로 쓴 PR도 받습니다.
- PR 하나에 일 하나. base는 `main`입니다.
- PR에는 무엇을 왜 바꿨는지, 어떻게 확인했는지, 확인하지 못한 것은 무엇인지 적습니다.

## 클린룸 원칙

- 다른 프로젝트의 코드를 복사하거나 번역하지 않습니다. 라이선스가 허용하더라도 하지 않습니다.
- 개념, 알고리즘, 공개 문서의 동작 설명은 참고할 수 있습니다. 참고한 출처는 설계 문서에 적습니다.
- 외부 도구의 소스 코드를 읽고 같은 기능을 구현했다면 그 사실을 PR에 밝힙니다.
- 의존성으로 가져다 쓰는 것은 복사가 아닙니다.

LLM으로 쓴 코드도 받습니다. 낸 사람이 읽고 책임질 수 있어야 하고, 위 원칙이 그대로 적용됩니다.

## 라이선스

기여는 [MIT](LICENSE-MIT) 또는 [Apache-2.0](LICENSE-APACHE)의 이중 라이선스로 제공됩니다. 의사 결정 방식은 [GOVERNANCE.md](GOVERNANCE.md)에 있습니다.

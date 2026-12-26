# 보안 문제 알리기 / Reporting a vulnerability

**공개 이슈에 적지 말아 주세요.** 저장소의 **Security** 탭에서 [Report a vulnerability](https://github.com/narnarman/treadmill/security/advisories/new)로 비공개로 알려 주세요. 그 단추가 보이지 않으면 자세한 내용 없이 "보안 문제를 알릴 비공개 창구가 필요하다"는 이슈만 열어 주세요.

*Please do not open a public issue. Use [Report a vulnerability](https://github.com/narnarman/treadmill/security/advisories/new) in the Security tab. If the button is not there, open an issue that only asks for a private channel, without details. English is fine.*

## 적어 주면 좋은 것

- `treadmill --version`, 배포판, `[sandbox]` 설정, 병합 모드
- 재현하는 방법. 가짜 에이전트([tests/agents](tests/agents/README.md))로 재현되면 가장 좋습니다
- 무엇을 얻을 수 있는지(읽기, 쓰기, 실행, 병합)

원장이나 실행 기록을 붙일 때는 토큰과 주소를 지워 주세요.

## 받은 뒤

한 사람이 유지하는 프로젝트라 약속은 작게 합니다. 7일 안에 받았다고 답하고, 30일 안에 고칠지와 언제 고칠지를 알립니다. 고친 버전이 나온 뒤에 알려 준 사람과 함께 공개합니다. 원하지 않으면 이름은 적지 않습니다.

## 고치는 버전

1.0 전에는 가장 최근 릴리즈만 고칩니다. 아직 릴리즈가 없으므로 지금은 `main`입니다.

## 무엇이 취약점인가

에이전트가 쓴 글과 코드는 신뢰하지 않는 입력입니다. 그것이 아래 가운데 하나를 하면 취약점입니다.

- 샌드박스를 켰는데 가둔 명령이 밖에 쓰거나, 홈과 상태 디렉터리를 읽거나, 막은 네트워크에 닿는다
- 엔진의 권한이나 포지 토큰으로 무엇을 실행하거나 얻는다
- 판정을 속이거나 보호 경로, 병합 모드를 돌아서 병합된다
- 원장, PR, 웹훅, 로그로 비밀이 나간다
- 예산이나 멈춤을 무시하고 계속 돈다

다음은 알려진 한계입니다([보안 안내](docs/security/README.md#막지-못하는-것)).

- `[sandbox] kind = "none"`에서 에이전트와 게이트가 운영자의 권한으로 도는 것
- 게이트를 통과하지만 좋지 않은 코드가 `auto` 모드에서 병합되는 것
- 허용한 호스트로 데이터가 나가는 것

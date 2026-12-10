# 한데 채널 어댑터 설계 (#213 2단계)

> 상태: **설계 문서**. 구현되지 않았다. 코드 착수는 이 문서를 검토한 뒤 따로
> 승인한다. 이 문서의 계약 설명은 2026-12-10에 공개 저장소의 코드와 문서를
> 읽어 정리한 것이고, 실제 봇과 붙여 실행해 확인한 것은 아니다.

## 1. 목표와 범위

Danso의 두 번째 채널 어댑터를 「한데」로 붙인다. 한데 쪽에는 방의 메시지를
에이전트에게 넘기는 **상주 JSON 한 줄 포트**가 이미 있고, 지금은 ccc-node의
한데 브리지가 그 포트의 응답기 자리를 맡는다. Danso 어댑터는 같은 자리에
들어가는 또 하나의 응답기다.

- 한다: 포트의 응답기 쪽을 Rust로 구현하고, 턴 실행은 `channel/`의 공용
  실행기를 쓴다(#214 · #238 · #239로 옮겨 둔 것).
- 하지 않는다: 릴레이 접속, MLS, 방 멤버십, 메시지 저장. 이것은 봇의 일이다.
  어댑터는 네트워크 리스너를 열지 않는다.
- 하지 않는다: ccc-node 브리지를 대체하는 배포. 이 문서는 Danso 안의
  어댑터만 다룬다.

계약의 정본은 Danso 밖에 있다.

| 무엇 | 어디 |
|---|---|
| 포트 프로토콜(프레임 · 한도 · 오류) | `family-messenger` `docs/FLEET-WORKER.md` |
| 봇 쪽 구현(대기열 · 커서 · 재접속) | `family-messenger` `archive/native-mls/bot/src/responder.rs` · `session.rs` |
| 응답기 쪽 참조 구현 | `ccc-node` `bridge/core/hande/transport.py` · `docs/hande-frontend.md` |
| 작업 상태 줄(status-v1) | `family-messenger` `archive/native-mls/STATUS-V1.md` |

## 2. 전달 계약 요약

### 2.1 연결

- 응답기가 유닉스 소켓의 **서버**이고 봇이 **클라이언트**다(`--responder-unix`).
- 프레임은 UTF-8 JSON 한 줄이다. 봇이 보내는 줄은 64 KiB, 응답기가 보내는
  줄은 512 KiB가 상한이다. 잘못된 JSON이나 상한을 넘는 줄은 연결을 닫는다.
- 연결은 하나만 받는다. 살아 있는 연결이 있으면 두 번째 연결은 거절한다.
- 응답기가 5초 안에 쓰지 못하면 연결을 끊는다. 봇의 출력 정체가 응답기의
  종료를 막지 않게 하기 위해서다.
- 소켓 파일은 데이터 디렉터리의 `responder.sock`이다. 시작할 때 그 경로에
  응답하는 소켓이 있으면 다른 응답기가 이 디렉터리를 맡고 있는 것이므로
  시작을 거부한다. 응답이 없는 소켓 파일은 지우고 새로 만든다. 소켓이 아닌
  파일은 건드리지 않고 오류로 끝낸다.
- 이 포트는 인증 수단이 아니다. 누가 보낼 수 있는지는 봇이 먼저 거르고,
  응답기는 소켓의 파일 권한과 자기 허용 목록으로 다시 거른다(§6).

### 2.2 프레임

1차 구현에서 다루는 것만 적는다. 나머지는 §8에 미룬 목록으로 둔다.

| 방향 | 프레임 | 뜻 |
|---|---|---|
| 봇 → 응답기 | `turn{turn_id, prompt, session_id, sender, room_kind[, room]}` | 턴 하나를 시작한다 |
| 봇 → 응답기 | `cancel{turn_id}` | 돌고 있는 턴을 멈춘다 |
| 응답기 → 봇 | `rejected{turn_id, reason}` | 받지 않았다(`busy` · `room-not-allowed` · `sender-not-allowed` · `invalid-turn` · `invalid-turn-id` · `unknown-command`) |
| 응답기 → 봇 | `session{turn_id, session_id}` | 이 턴이 쓰는 세션 |
| 응답기 → 봇 | `interim{turn_id, text, kind:"status"}` | 작업 상태 한 줄(앱은 보낸이별 임시 말풍선 하나로 갱신) |
| 응답기 → 봇 | `control{turn_id, accepted}` | `cancel`을 받았는지 |
| 응답기 → 봇 | `result{turn_id, status, text, session_id[, reason]}` | 턴의 끝. `status`는 `complete` 또는 `uncertain` |

`turn_id`는 봇이 만든다. `t-<seq>` 또는 `t-<room>-<seq>` 모양이고 형식은
`[A-Za-z0-9_-]{1,128}`이다.

### 2.3 Telegram과 다른 점

| 항목 | Telegram | 한데 |
|---|---|---|
| 대화 식별 | `chat_id`(정수) 하나 | 보낸 사람(actor)과 방 이름, 둘 다 문자열 |
| 수신 위치 | 어댑터가 `update_id`를 확정한다 | 봇이 릴레이 커서를 갖는다. 어댑터에는 커서가 없다 |
| 중복 방지 | 어댑터가 `last_update_id`로 거른다 | 봇의 inbox가 거른다. 어댑터는 `turn_id`마다 `result`를 정확히 하나 낸다 |
| 진행 표시 | 보낸 메시지 하나를 고친다 | 고치는 프레임이 없다. 같은 `turn_id`로 상태 줄을 다시 보낸다 |
| 턴 중 메시지 | 어댑터가 후속 큐에 넣는다 | 봇이 대기열에 넣는다. 어댑터에는 턴 뒤에만 온다 |
| 중단 | `/stop` 텍스트 | `cancel` 프레임(봇이 `/stop`을 가로챈다) |
| 재시작 | 어댑터가 끊긴 턴을 알린다 | 봇이 `uncertain(responder_restart)`을 알린다. 재실행은 없다 |
| 단일 소비자 | 토큰 잠금 파일 | 소켓의 단일 연결 |

## 3. 대화 키

- 보낸 사람은 `turn.sender`로 온다. 모양은 `@<기기 ID>:hande`이다. 기기 ID의
  첫 `-` 앞이 actor다(예: `owner-phone-1a2b3c` → `owner`). actor는
  `[A-Za-z0-9_]{1,32}`이어야 한다.
- 방은 `turn.room`으로 온다. 형식은 `[A-Za-z0-9_-]{1,64}`이다. 봇이 방 프레임을
  켜지 않았으면 이 필드가 없고, 그때는 설정의 첫 방으로 본다.
- 대화 키는 `<actor>-<room>`이다.
  - actor에는 `-`가 들어갈 수 없으므로 첫 `-`가 경계이고, 서로 다른 (actor,
    방) 쌍이 같은 키가 되지 않는다.
  - 길이는 최대 97바이트다. 기록 파일 이름(`conversations/<키>.json`)과 health
    문서의 키로 그대로 쓸 수 있다.
- `channel::conversation::ConversationKey`에 이 형태를 만드는 생성자를 더한다.
  허용 문자와 길이를 여기서 검사한다(#239에서 미뤄 둔 문자열 생성자).
- **1차는 1:1 방만 받는다.** 공용방은 누구의 세션과 메모리를 쓸지부터 정해야
  한다(§9 결정 1).
  - 프레임만으로는 1:1 방과 공용방을 가릴 수 없다. 봇은 `room_kind`에 늘
    같은 값을 싣는다. 그래서 허용 방 목록이 그 구분을 맡는다: 운영자가 1:1
    방만 목록에 넣고, 목록에 없는 방은 `room-not-allowed`로 거절한다.
  - 목록에 공용방을 넣으면 그 방에서도 사람마다 따로 대화가 생긴다(키가
    actor를 포함하므로). 답은 방의 모두에게 보인다.

ccc-node는 이 문자열들을 해시해 정수로 바꿔 쓴다. 기존 코드가 정수 키였기
때문이고 계약의 일부가 아니다. Danso는 문자열 키를 그대로 쓴다.

## 4. 커서와 멱등

- 어댑터는 수신 위치를 저장하지 않는다. 대화 기록에 `last_update_id`에
  해당하는 필드가 없다.
- 어댑터가 지킬 것은 하나다. **받아들인 `turn_id`마다 종단 `result`를 정확히
  하나 낸다.** 거절한 턴에는 `rejected`만 낸다.
- 한 번에 한 턴만 돈다. 턴이 도는 중에 온 `turn`은 `rejected busy`다.
  대화가 달라도 마찬가지다(봇이 한 번에 하나씩 보낸다).
- 같은 `turn_id`가 다시 와도 어댑터는 기억하지 않는다. 턴이 돌고 있으면
  `busy`이고, 아니면 새 턴으로 실행한다. 재전송을 막는 것은 봇의 inbox다.
  포트에 실행 전 확인 응답이 없으므로 정확히 한 번 실행을 어댑터가 보장할
  수는 없다.
- 연결이 끊기면 돌던 턴을 멈춘다(`cancel`과 같은 길). 새 연결에는 이전 연결의
  대기 상태를 넘기지 않는다.
- 어댑터가 재시작하면 기록의 「턴이 접수됨」 표시(`turn_active`)를 지우기만
  한다. 방에 알리지 않는다. 그 턴의 결말은 봇이 이미 알렸다. 저널은 보존하고
  재실행하지 않는다(Telegram 어댑터와 같은 원칙).

## 5. 턴의 흐름

1. `turn`을 검사한다: 형식, 허용된 actor, 허용된 방, 1:1 방 여부. 틀리면
   `rejected`.
2. 본문이 `/명령`이면 `channel::commands::parse_command`로 해석하고, 모델을
   돌리지 않고 `result complete`로 답한다(§5.2).
3. 아니면 `channel::turn::prepare_turn`으로 세션과 모델을 정하고 대화 슬롯을
   잡는다. `session{turn_id, session_id}`를 보낸다.
4. `channel::runner`로 턴을 시작한다. 진행 중에는 `format_progress`가 만든 한
   줄을 `interim{kind:"status"}`로 보낸다. 도구가 끝났을 때와 주기(heartbeat)에
   맞춰 보낸다.
5. 턴이 끝나면 `result`를 보낸다.
   - 답이 있으면 `status:"complete"`와 본문.
   - 실패하면 `status:"uncertain"`과 `reason:"error"`. 오류 본문은 싣지 않는다.
     **봇은 사용자 중단이 아닌 `uncertain`을 받으면 이 응답기를 끝난 것으로
     본다.** 돌던 턴과 대기 중이던 메시지를 모두 `worker_gone`으로 알리고
     포트를 닫는다(봇 `responder.rs`의 `fail`). 평범한 턴 실패 한 번에 이
     비용을 치를지는 §9 결정 7이다.
   - `cancel`로 멈췄으면 `control{accepted:true}` 뒤에
     `status:"uncertain"`, `reason:"cancelled"`.
6. 사용량을 기록하고 슬롯을 놓는다.

`ActiveTurn<P>`의 `P`는 한데에서 봇이 준 `turn_id`(문자열)다. 진행 표시와
결과를 그 값에 붙여 돌려보낸다.

### 5.1 긴 답

봇은 게시하는 글을 8 KiB에서 자른다. ccc-node 브리지는 그보다 긴 답을
`(k/N)` 쪽으로 나눠, 앞쪽은 `interim{kind:"part"}`로 마지막 쪽은 `result`로
보낸다. 1차에 이 분할을 넣을지는 §9 결정 3이다. 넣지 않으면 긴 답은 봇이
자른 채로 보인다.

### 5.2 명령

명령은 일반 `turn`의 본문으로 온다. 봇이 턴 중의 메시지를 대기열에 두므로,
명령도 돌고 있는 턴이 끝난 뒤에 도착한다.

| 명령 | 1차 | 비고 |
|---|---|---|
| `/new` · `/resume` · `/history` | 지원 | Telegram과 같은 응답(`channel::commands`) |
| `/model` · `/effort` · `/usage` | 지원 | 같다 |
| `/distill` · `/memory_promote` | 지원 | 같다 |
| `/stop` | 프레임으로만 | 봇이 `cancel`로 바꿔 보낸다. 텍스트로는 오지 않는다 |
| `/task` · `/task_pause` · `/task_resume` | 미지원 | 일시정지 명령이 턴 중에 도착할 수 없다(봇 대기열). §9 결정 4 |
| `/start` | 지원 | 안내 문구만 채널에 맞게 |

후속 큐(`queue_follow_up`)는 쓰지 않는다. 대기열은 봇에 있다.

## 6. 접근 제어와 보안

- 소켓은 owner-only(0700) 데이터 디렉터리 안에 만들고 모드는 0600이다.
  접속한 상대의 uid가 자기 uid와 같은지 확인한다.
- 허용 actor 목록과 허용 방 목록을 설정으로 받는다. 둘 중 하나라도 비어
  있으면 모든 턴을 거절한다(fail-closed). Telegram의 사용자 허용 목록과 같은
  원칙이다.
- 프롬프트 본문, 답 본문, 기기 ID를 로그에 남기지 않는다. 로그에는 프레임
  종류와 크기, `turn_id`, 거절 사유만 남긴다.
- 도구 실행의 샌드박스 정책과 자원 한도는 Telegram 서비스와 같은
  `RunSettings`를 쓴다. 어댑터가 따로 권한을 넓히지 않는다.
- 봇이 준 `session_id`는 쓰지 않는다. 세션은 어댑터의 대화 기록이 정한다.
  다른 대화의 세션을 가리키는 값이 들어와도 영향이 없게 하기 위해서다.

## 7. 모듈 구조

```
src/hande/
  mod.rs      설정 해석(HandeConfig), `danso hande` 진입점
  port.rs     프레임 타입(serde), 형식 검사, 크기 한도
  server.rs   유닉스 소켓, 단일 연결, 줄 단위 읽기, 쓰기 시간 제한
  access.rs   actor · 방 허용 목록, sender → actor
  store.rs    대화 기록(conversations/<키>.json), TurnRecord 구현
  service.rs  턴의 흐름(§5), 재시작 정리
```

- 설정 키는 `hande.*`(`config.toml`)와 `DANSO_HANDE_*`(환경)로 둔다. 해석
  순서는 Telegram과 같다(환경 → 파일 → 기본값). 데이터 디렉터리 기본값은
  `$DANSO_HOME/hande`다.
- 대화 기록은 Telegram의 `ConversationRecord`를 재사용하지 않는다. 그 타입은
  `chat_id` · `last_update_id` · `progress_message_id`를 가진 공개 타입이다.
  한데 기록은 세션 포인터, 이전 세션, 모델 · effort, 사용량, `turn_active`만
  갖고 `TurnRecord`를 구현한다.
- `channel/`에 더할 것:
  - `ConversationKey`의 문자열 생성자(§3).
  - 턴을 띄우고 끝내는 흐름 가운데 두 어댑터에 같은 부분. #239에서 Telegram에
    남겨 둔 `launch_turn` · `finish_turn`을 한데 구현과 나란히 놓고, 실제로
    겹치는 부분만 옮긴다. 미리 추상화하지 않는다.
- health 문서는 지금 `telegram` 섹션을 가진다(danso-ops 스키마). 한데
  어댑터가 health를 쓰려면 #213 ③(상태 · 진단 일반화)이 먼저 필요하다(§9
  결정 5).

## 8. 1차에서 미루는 것

| 무엇 | 왜 |
|---|---|
| 승인 프레임(`approval` · `approve` · `deny`) | Danso의 채널 서비스에 승인 흐름이 없다. Telegram 어댑터도 같다 |
| 도구 프레임(`tool` · `tool-result`) | 봇의 방 관리 도구를 에이전트에 여는 기능. 별도 설계 |
| 첨부(`attachment`, 수신 · 송신) | 봇과 브리지 양쪽에서 기본이 꺼져 있다 |
| 노드 발신(`notice`) | 턴과 무관한 알림. cron · 알림 기능과 함께 본다 |
| 공용방 | §9 결정 1 |
| 다른 봇의 알림을 턴으로 받기(`peer: true`) | 사람의 요청이 아니고 답이 게시되지 않는다. `rejected`(`peer-not-supported`)로 답한다 |
| 진행자를 거친 턴(`via: "moderator"`) | 진행자 방 설정이 없다. `room-not-allowed`로 답한다(참조 구현이 설정되지 않은 방에 주는 사유와 같다) |
| 긴 작업(`/task`) | §9 결정 4 |

봇은 모르는 출력 프레임 종류를 무시한다. 어댑터는 다루지 않는 입력
프레임(미룬 `approve` · `deny` · `tool-result` 등)에
`rejected{reason:"unknown-command"}`로 답한다. 참조 구현과 같은 동작이다.
미룬 기능이 없어도 포트는 동작한다.

## 9. 결정이 필요한 것

1. **공용방**: 1차에서 거절한다(권장). 받으려면 대화 키(방 단위인지 사람
   단위인지)와 메모리 범위(`shared`)를 먼저 정해야 한다.
2. **메모리 범위**: 1:1 방은 actor 기준의 `private-…` 범위를 쓴다(권장,
   unified-design §5.7과 같은 형식). 범위를 만드는 키 파일은 채널마다 따로 둔다.
3. **긴 답 분할**: 1차에 넣는다(권장). 넣지 않으면 8 KiB를 넘는 답이 잘려
   보인다. 분할 규칙은 ccc-node `reply_split.py`의 순서(제목 → 빈 줄 → 목록 →
   줄)를 따르되 처음에는 줄 단위 분할만 구현할 수 있다.
4. **긴 작업**: 1차에서 뺀다(권장). 일시정지를 프레임으로 받는 방법이 포트에
   없다.
5. **health**: 1차는 health 문서를 쓰지 않고 #213 ③ 뒤에 붙인다(권장). 대신
   `danso hande`의 종료 코드와 로그로 상태를 본다.
6. **배치**: 한 호스트에서 ccc-node 한데 브리지와 Danso 어댑터를 함께 돌릴지,
   소켓 경로를 어떻게 나눌지. 운영 결정이고 이 문서의 범위 밖이다.
7. **턴 실패를 어떻게 알릴지** — 결정됨(2026-12-10): 실패의 종류로 나눈다.
   - 프로바이더 오류처럼 응답기가 멀쩡한 실패는 `complete`에 실패 안내 문구를
     실어 보낸다. Telegram 어댑터가 실패를 일반 글로 알리는 것과 같고, 봇의
     대기열은 이어서 처리된다.
   - 응답기 자체를 믿을 수 없게 된 경우(중단이 듣지 않는 턴 등)에만
     `uncertain`을 보낸다. 계약대로 봇은 응답기를 끝난 것으로 보고 대기 중이던
     메시지를 버린다.

## 10. 시험 계획

실제 릴레이, 실제 봇, 실제 기기는 쓰지 않는다(AGENTS.md: 합성 자격증명과
로컬 프로바이더).

- **단위 시험**
  - `port`: 프레임 해석과 형식 검사, 64 KiB 초과, 잘못된 JSON, 모르는 종류.
  - `access`: sender → actor, 허용 목록, 빈 목록은 전부 거절.
  - 대화 키: 문자와 길이, (actor, 방) 쌍이 서로 다른 키가 되는지.
  - 상태 기계: `busy`, `cancel` 뒤 `control`과 `result`의 순서, `turn_id`마다
    `result`가 정확히 하나.
- **통합 시험(`tests/hande_b1.rs`)**: 임시 디렉터리의 유닉스 소켓에 가짜 봇
  클라이언트를 붙이고, 프로바이더는 `telegram_b1`의 루프백 가짜를 쓴다.
  - 한 턴: `turn` → `session` → `interim(status)` → `result complete`.
  - 턴 중 두 번째 `turn` → `rejected busy`.
  - `cancel` → `control accepted` → `result uncertain/cancelled`.
  - 허용되지 않은 actor · 방 · 공용방 → `rejected`.
  - 명령: `/new` · `/history` · `/model`이 모델 호출 없이 답한다.
  - 연결 끊김: 돌던 턴이 멈추고, 새 연결이 다음 턴을 받는다.
  - 재시작: `turn_active`가 남은 기록을 정리하고 재실행하지 않는다.
  - 두 번째 연결 거절, 큰 프레임에서 연결 종료.
- **계약 대조**: `FLEET-WORKER.md`의 예시 프레임을 고정 벡터로 두고 해석 ·
  직렬화가 글자 그대로 맞는지 본다. 계약이 바뀌면 이 벡터가 먼저 깨진다.
- **기존 시험 보존**: `telegram_b1`과 fresh-env는 수정 없이 통과해야 한다.
  공용 코드로 옮기는 부분은 #238 · #239와 같은 방식(문구 대조)으로 확인한다.
- **경합 주의**: 한 디렉터리에서 서비스를 다시 만드는 시험은 앞 서비스가
  끝났는지 기다린 뒤 진행한다(#240에서 배운 것).
- 실제 봇과의 연동 확인은 구현 뒤 별도 승인으로 한다. 이 계획에 없다.

## 11. 순서

1. #240(시험 경합) 수정이 먼저 머지된다.
2. 이 문서를 검토하고 §9를 결정한다.
3. 코드 착수 승인 뒤: `port` · `access` · 대화 키 → `server` → `store` →
   `service` → 통합 시험 순으로 PR을 나눈다. 각 PR은 Telegram 동작을 바꾸지
   않는다.

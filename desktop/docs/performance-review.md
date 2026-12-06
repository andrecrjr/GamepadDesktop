# Revisão de performance e troca automática de entrada

Análise do app desktop (Rust) feita em 2026-11-16 sobre a versão 0.7.0. A extensão de navegador está fora do escopo.

## Situação

| Item | Situação |
| --- | --- |
| 1.1 Falhas de entrada não derrubam o runtime (`apply_all`) | Feito |
| 1.1 Sincronização única do cursor com recuperação; cursor visível com entrada física; `DestroyCursor` na falha | Feito |
| 1.1 Restauração do cursor limitada a ~2 s | Feito |
| 1.1 Movimento sem `GetCursorPos` / vários monitores | Enigo/`SendInput`; em erro, fallback por `GetPhysicalCursorPos` + `SetPhysicalCursorPos` |
| 1.1 Restaurar cursor em `WM_ENDSESSION` / processo vigia | Pendente — reabrir o app já restaura |
| 1 Troca automática: `MouseController::yield_to_physical_input`; Windows via `WH_MOUSE_LL` + `LLKHF_INJECTED` no hook existente; Linux via `/dev/input` (`linux_physical_input.rs`) | Feito; o critério de retorno é o controle voltar ao neutro (sem temporizador) |
| 2.1 Reescaneamento só em eventos de hotplug do SDL (fallback de 5 s) | Feito |
| 2.2 Intervalo adaptativo: 8 ms em uso, 16 ms após 1 s parado, 100 ms sem controle | Feito (sem `wait_event_timeout`: sem vídeo, o SDL espera em laço de 1 ms) |
| 3 Repintura do painel: 100 ms parado, 16 ms com onboarding/teclado | Feito |
| 2.3, 2.4, 2.5, 4 | Não feito — ganho pequeno frente ao código; reavaliar com medição |

Validação física pendente: Windows (hooks, cursor, UAC/tela de bloqueio) e Linux com acesso a `/dev/input`.

## Como o loop funciona hoje

```
worker (runtime::run) — a cada ~8 ms com controle, 16 ms sem
  ├─ Gamepads::poll      → descarta eventos SDL, gamepads.update(), reescaneia a cada 500 ms
  ├─ update_input        → lock no estado, MouseController::update → Vec<Action>
  ├─ sync_platform_controls → lock(s), escala do cursor, update_mouse_mode
  ├─ apply_action        → Platform::apply (uinput no Linux, enigo/SendInput no Windows)
  ├─ save_after_quiet_period → lock + monta DesktopPreferences e compara
  ├─ update_keyboard_overlay → Wayland / teclado de toque
  └─ thread::sleep(8 ms)

UI (eframe) — repinta a cada 16 ms, sempre
  └─ DesktopRuntime::state() → clone completo de RuntimeState
```

## 1. Troca automática para mouse e teclado físicos (prioridade)

### Problema

Hoje não existe detecção de entrada física. Enquanto o controle está conectado e no modo Desktop:

- O analógico com drift fora da zona morta, ou a mão apoiada no controle, continua enviando `Move`/`Scroll` e “briga” com o mouse físico.
- Um clique mantido pelo controle (A segurado, arrasto) continua pressionado enquanto o usuário usa o mouse.
- O seletor Alt+Tab do controle mantém `Alt` pressionado; o teclado físico digita com Alt preso.
- **Windows:** ao pausar com Start + Select para usar o mouse, `PausedCursor::sync` (`windows_navigation.rs:155`) esconde *todas* as formas do cursor do sistema (`set_cursor_hidden`, `windows.rs:547`), porque `hidden = !enabled && connected`. O usuário pega o mouse físico e não vê o ponteiro. O mesmo vale para o modo Jogo com o controle conectado.

### Comportamento proposto

Estado novo no runtime: `InputOwner::{Gamepad, Physical}`.

1. Entrada física detectada enquanto o dono é `Gamepad` →
   - libera cliques mantidos e o D-pad (`MouseController::release`);
   - encerra o seletor de janelas (`finish_window_switcher(true)`), soltando `Alt`;
   - `require_neutral()` (o controle precisa voltar ao neutro);
   - restaura o cursor do Windows (não chamar `set_cursor_hidden(true)` enquanto o dono for `Physical`);
   - descarta `Move`/`Scroll`/cliques do controle.
2. Volta ao `Gamepad` quando: não houve entrada física por ~300 ms **e** o controle sai do neutro (stick além da zona morta ou botão pressionado). Sem notificação a cada troca; no máximo um indicador no painel.
3. Não mexer em `settings.enabled` (pausa explícita do usuário) nem no modo Jogo; a troca é transitória e não persiste em `preferences.json`.
4. Enquanto o teclado visual está aberto, entrada de teclado físico fecha-o (o usuário claramente tem teclado).

O núcleo é testável sem plataforma: `MouseController::update` recebe um `physical_input_at: Option<Instant>` (ou um `bool` “houve entrada física desde o último tick”) e os testes seguem o mesmo padrão de `tests/control.rs` — primeiro o teste vermelho, depois a implementação.

### Detecção por plataforma

O ponto crítico é **não contar a própria entrada injetada** pelo app.

| Plataforma | Abordagem recomendada | Por quê |
| --- | --- | --- |
| Windows | Hook de mouse de baixo nível (`WH_MOUSE_LL`) e flag `LLMHF_INJECTED` para separar entrada física das chamadas via `SendInput` (`windows_gamepad_hook.rs`). | Sem registro Raw Input nem janela auxiliar; os eventos injetados são ignorados. |
| Windows (alternativa) | Ampliar o `WH_KEYBOARD_LL` existente para checar `LLKHF_INJECTED`; adicionar `WH_MOUSE_LL` com `LLMHF_INJECTED`. | Mais simples, mas um hook LL de mouse roda a cada movimento físico; callback precisa ser só um `store` atômico. |
| Windows (não usar) | `GetLastInputInfo` | Conta o `SendInput` do próprio app; não distingue físico de injetado. |
| Linux (X11 e Wayland) | Abrir `/dev/input/event*` com `evdev`, filtrar dispositivos com `REL_X`/`BTN_LEFT` ou `KEY_A`, **excluir** “Gamepad Desktop Mouse/Keyboard” (os `VirtualDevice` criados em `linux.rs`) e o próprio controle; ler em modo não bloqueante numa thread com `poll`/epoll (o crate `rustix` já é dependência). Sem `EVIOCGRAB`. | Funciona em X11 e em qualquer compositor Wayland, que não oferece observação global de entrada. Requer leitura em `/dev/input` (grupo `input`); sem permissão, a função fica desativada e o painel informa — não deve impedir o runtime de iniciar. |
| Linux X11 (alternativa) | XInput2 `XI_RawMotion`/`XI_RawKeyPress`, filtrando o `sourceid` dos dispositivos virtuais. | Sem permissões extras, mas só X11. |

Hotplug de mouse/teclado no Linux: reescanear `/dev/input` ao receber `inotify` em `/dev/input` ou, mais simples, a cada poucos segundos na thread de detecção.

### Validação

- Testes de unidade: entrada física com A segurado gera `Mouse(Left, false)`; `Move` é descartado até neutro + 300 ms; Alt do seletor é liberado; pausa explícita permanece.
- Manual: drift simulado (stick levemente inclinado) + mouse físico; arrasto interrompido; Alt+Tab aberto + digitar; Windows com Start + Select → cursor visível.

### 1.1 Cursor some e o runtime para com erro (Windows)

Caminhos encontrados que levam a “o mouse some” e/ou “dá erro”:

1. **Qualquer falha de envio derruba o runtime inteiro.** Em `runtime::run`, `apply_action(...)?` propaga o erro de `Platform::apply` e encerra o worker; o painel mostra o erro e exige **Tentar novamente**. No enigo 0.6, `SendInput` que não insere todos os eventos vira `InputError::Simulate("... blocked by UIPI")`. Isso acontece em situações normais: janela elevada em foco (Gerenciador de Tarefas, instalador, prompt do UAC), tela de bloqueio, Ctrl+Alt+Del.
2. **O movimento relativo do enigo lê a posição do cursor.** Com as configurações padrão (`windows_subject_to_mouse_speed_and_acceleration_level: false`), `move_mouse(.., Rel)` faz `GetCursorPos` e depois um movimento **absoluto** normalizado pelo **monitor principal** (sem `MOUSEEVENTF_VIRTUALDESK`). Consequências:
   - `GetCursorPos` falha na área de trabalho segura (bloqueio/UAC) → erro → runtime para (item 1);
   - em vários monitores, o ponteiro não alcança direito monitores secundários ou à esquerda/acima do principal;
   - com mouse físico em uso, ler a posição e escrever outra absoluta “puxa” o cursor de volta — é parte da briga entre controle e mouse.
3. **Cursor escondido por projeto.** `PausedCursor` esconde todas as formas do cursor do sistema quando o controle está conectado e o modo Desktop está pausado **ou** no modo Jogo. Quem pega o mouse físico nessas situações não vê o ponteiro.
4. **Ocultação parcial sem recuperação.** `Platform::update_keyboard_overlay` faz `paused_cursor.sync(...)?` sem a recuperação que `update_mouse_mode` tem. Se `set_cursor_hidden(true)` falhar no meio do laço, algumas formas ficam ocultas, `PausedCursor.hidden` fica `true` e os ticks seguintes não tentam de novo. O erro ainda aparece como “teclado indisponível”. Antes disso, `SetPhysicalCursorPos(...)?` pode retornar cedo e pular a sincronização do hook e do cursor.
5. **Processo encerrado à força deixa o cursor invisível na sessão.** `SetSystemCursor` vale até o próximo `SPI_SETCURSORS`. Se o processo for finalizado pelo Gerenciador de Tarefas, travar com abort ou sair por `process::exit(1)` do watchdog após uma restauração que falhou, o cursor só volta quando o app for aberto de novo (`Platform::new` restaura) ou após novo login.
6. **Restauração com laço infinito.** `retry_cursor_restore` tenta para sempre a cada 100 ms. Se `SPI_SETCURSORS` falhar de forma persistente (hipótese: sessão bloqueada ou desconectada — precisa ser confirmado), o worker não termina, a UI fica em “Finalizando a limpeza…” e o watchdog mata o processo — caindo no item 5.
7. `set_cursor_hidden` não chama `DestroyCursor` quando `SetSystemCursor` falha (vazamento pequeno de handle).

**Correções propostas:**

- Tratar falhas de entrada como transitórias: registrar, liberar botões/Alt, mostrar status no painel e **continuar** o loop; parar o runtime só após N falhas seguidas ou em erros de inicialização. Teste: um `Platform` falso que falha uma vez não encerra o loop.
- Trocar o movimento do enigo por `SendInput` próprio com `MOUSEEVENTF_MOVE` relativo, compensando a aceleração (ou desligando-a só nos eventos injetados), ou usar `SetPhysicalCursorPos` com limites de `SM_XVIRTUALSCREEN/SM_CXVIRTUALSCREEN`. Remove a leitura de `GetCursorPos` do caminho quente e corrige vários monitores.
- Não esconder o cursor quando houver entrada física (item 1) e, no modo pausa do Desktop, considerar não esconder.
- Unificar a sincronização do cursor numa função só, com a mesma recuperação nos dois caminhos e um “estado desconhecido” após falha parcial, para que o próximo tick tente restaurar de novo.
- Limitar `retry_cursor_restore` (ex.: 2 s) e, ao desistir, registrar o erro em vez de bloquear.
- Para encerramento forçado: um processo vigia leve, ou restaurar os cursores na inicialização e em `WM_ENDSESSION`, e documentar que reabrir o app restaura o cursor.

## 2. Loop do worker

### 2.1 Reescaneamento de dispositivos a cada 500 ms (alto impacto)

`Gamepads::poll` (`gamepads.rs`) chama `joysticks.joysticks()` e **abre** (`joysticks.open(id)`) cada joystick a cada 500 ms só para ler nome/GUID. Abrir um dispositivo HID/evdev é caro, aloca `String`s e pode acordar controles Bluetooth. Ao mesmo tempo, `for _ in self.events.poll_iter() {}` descarta justamente os eventos de hotplug.

**Proposta:** tratar `JoyDeviceAdded`/`JoyDeviceRemoved`/`ControllerDeviceAdded`/`ControllerDeviceRemoved` (e o remapeamento) do `EventPump` e só reescanear quando chegar um deles. Para nome/GUID sem abrir o dispositivo, usar as funções por ID do SDL3 (`SDL_GetJoystickNameForID`, `SDL_GetJoystickGUIDForID`). Manter um reescaneamento de segurança lento (ex.: 5 s).

### 2.2 Intervalo fixo de 8 ms, mesmo parado

Com o controle conectado e neutro, o loop roda 125×/s fazendo todo o trabalho (locks, comparações, overlay, preferências) sem emitir nada.

**Proposta:** intervalo adaptativo.
- Stick fora do neutro, botão pressionado, teclado visual aberto ou repetição de direção ativa → 8 ms (latência atual preservada).
- Neutro por > 1 s → aguardar com `EventPump::wait_event_timeout(~50 ms)`: qualquer evento de botão/eixo do SDL acorda o loop imediatamente, então a latência do primeiro toque não piora.
- Sem controle → `wait_event_timeout(250–500 ms)`; o hotplug acorda o loop.
- Calcular o próximo prazo a partir do início do tick (`deadline = last + interval`), em vez de dormir 8 ms depois do trabalho, para reduzir jitter do ponteiro.

Ajustar o teste `runtime_keeps_the_active_poll_rate_and_backs_off_when_disconnected` para o novo contrato.

### 2.3 Contenção do mutex de estado

Por tick o worker trava `Mutex<RuntimeState>` de 6 a 8 vezes (seleção, suporte do localizador, `update_input`, `sync_platform_controls` 2–3×, preferências, overlay). A UI trava o mesmo mutex a 60 Hz e clona o `RuntimeState` inteiro (`Vec<GamepadInfo>`, `KeyboardSession`, `String`s).

**Proposta:**
- Um único bloco por tick: copiar para um struct local `TickInputs` (selected, pending_mapping, settings, cursor scale, onboarding ativo) e publicar os resultados num segundo bloco no fim.
- Contador `generation: u64` em `RuntimeState`, incrementado quando algo visível muda; a UI só clona quando a geração mudou.

### 2.4 Persistência de preferências

`save_after_quiet_period` monta um `DesktopPreferences` e compara com o salvo a cada tick. Trocar por uma flag/geração “preferências sujas” marcada em `configure*`, nas trocas de modo/pausa pelo controle e no fim do onboarding.

### 2.5 Alocações por tick

`MouseController::update` devolve `Vec<Action>` e `update_input` um `Vec<Notification>` novos por tick. Reaproveitar buffers (`actions.clear()`) ou usar um vetor pequeno inline. Ganho pequeno, mas no caminho quente.

## 3. Interface

`GamepadDesktopApp::ui` (`main.rs:280`) chama `request_repaint_after(16 ms)` incondicionalmente: o painel repinta ~60×/s mesmo sem mudanças — e, dependendo da plataforma, também recolhido na bandeja.

**Proposta:** repintar sob demanda. Guardar o `egui::Context` no runtime e chamar `ctx.request_repaint()` quando a geração do estado (item 2.3) mudar; manter repintura contínua só durante animações/demonstrações do onboarding e na tela de encerramento. Provavelmente é o maior ganho de CPU com o app ocioso.

## 4. Windows — itens menores

- `keyboard_click_target` aloca um buffer de 64 KiB na pilha e chama `OpenProcess`/`QueryFullProcessImageNameW` a cada clique sobre o teclado de toque. Guardar em cache por `process_id`.
- `update_native_dpad_target` roda a cada tick (com limite de 50 ms) quando o hook não está ativo; o caminho de `Action::Dpad` já força a atualização. Avaliar remover o refresh periódico.

## Ordem sugerida

1. Falhas de entrada transitórias sem derrubar o runtime e cursor do Windows (item 1.1).
2. Troca automática de entrada (item 1), com testes no `MouseController` e detecção Windows via Raw Input / Linux via evdev.
3. Hotplug por eventos SDL (2.1).
4. Repintura sob demanda da UI (3) + geração de estado (2.3).
5. Loop adaptativo com `wait_event_timeout` (2.2).
6. Demais itens.

Para medir, reaproveitar o método de [overlay-performance.md](overlay-performance.md): CPU do processo (user + system / elapsed) com o controle conectado e parado, com o controle em uso e sem controle, antes e depois de cada mudança.

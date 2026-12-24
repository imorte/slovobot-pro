const tg = window.Telegram?.WebApp;
function syncColorScheme() {
  const scheme = tg?.colorScheme || (window.matchMedia?.('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
  document.documentElement.dataset.scheme = scheme;
}
syncColorScheme();
if (tg) {
  tg.ready();
  tg.expand();
  try {
    tg.disableVerticalSwipes?.();
    tg.onEvent?.('themeChanged', syncColorScheme);
  } catch (_) {}
}

const state = {
  chatId: null,
  chatTitle: 'Словобот App',
  isAdmin: false,
  archiveTexts: true,
  profanityFilter: false,
  optedOut: false,
  dailyBannerDismissed: false,
  modules: {
    stats: true,
    reputation: true,
    quotes: true,
    daily: true,
    challenges: true,
    fun: true,
    miniapp: true,
  },
  activeTab: 'home',
  statsSub: 'overview', // overview | reputation
  playSub: 'quiz', // quiz | games
  moreSub: 'privacy', // privacy | admin
  quizMode: 'daily',
  quizView: 'play', // play | board | settings
  session: null,
  quizStart: null,
  quizAnswering: null,
  quizHinting: null,
  statsPeriod: '30d',
  blobUrls: [],
  viewGen: 0,
  pendingPublish: null,
};

const $title = document.getElementById('chat-title');
const $sub = document.getElementById('chat-sub');
const $tabs = document.getElementById('main-tabs');
const $subTabs = document.getElementById('sub-tabs');
const $content = document.getElementById('content');
const $btnSettings = document.getElementById('btn-settings');
const $toast = document.getElementById('toast');

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') node.className = v;
    else if (k === 'text') node.textContent = v;
    else if (k === 'checked') node.checked = Boolean(v);
    else if (k === 'disabled') node.disabled = Boolean(v);
    else if (k.startsWith('on') && typeof v === 'function') {
      node.addEventListener(k.slice(2).toLowerCase(), v);
    } else if (v !== false && v !== null && v !== undefined) {
      node.setAttribute(k, v === true ? '' : String(v));
    }
  }
  for (const child of children) {
    if (child !== null && child !== undefined) {
      node.appendChild(typeof child === 'string' ? document.createTextNode(child) : child);
    }
  }
  return node;
}

function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function revokeBlobs() {
  for (const u of state.blobUrls) URL.revokeObjectURL(u);
  state.blobUrls = [];
}

let toastTimer = null;
function showToast(msg) {
  $toast.textContent = msg;
  $toast.classList.remove('hidden');
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $toast.classList.add('hidden'), 2600);
}

function haptic(type, val) {
  try {
    if (type === 'impact') tg?.HapticFeedback?.impactOccurred(val || 'light');
    else tg?.HapticFeedback?.notificationOccurred(val || 'success');
  } catch (_) {}
}

function getInitData() {
  if (tg?.initData) return tg.initData;
  try {
    const hash = window.location.hash.startsWith('#') ? window.location.hash.slice(1) : '';
    const fromHash = new URLSearchParams(hash).get('tgWebAppData');
    if (fromHash) return fromHash;
  } catch (_) {}
  return '';
}

function authHeaders(extra = {}) {
  const initData = getInitData();
  return {
    Authorization: `tma ${initData}`,
    ...extra,
  };
}

async function apiJson(path, opts = {}) {
  const headers = authHeaders(opts.body ? { 'Content-Type': 'application/json' } : {});
  const resp = await fetch(path, {
    method: opts.method || 'GET',
    headers,
    body: opts.body ? JSON.stringify(opts.body) : undefined,
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    throw new Error(data.message || 'Ошибка запроса к серверу.');
  }
  return data;
}

async function loadAuthImage(url, imgEl, fallbackNode, onReady, onFail) {
  try {
    const resp = await fetch(url, { headers: authHeaders() });
    if (!resp.ok) throw new Error('img');
    const blob = await resp.blob();
    const objUrl = URL.createObjectURL(blob);
    state.blobUrls.push(objUrl);
    imgEl.src = objUrl;
    imgEl.classList.remove('hidden');
    if (fallbackNode) fallbackNode.classList.add('hidden');
    if (onReady) onReady();
  } catch (_) {
    if (fallbackNode) fallbackNode.textContent = 'Не удалось загрузить карточку.';
    if (onFail) onFail();
  }
}

async function bootstrap(startappOverride = null) {
  clear($content);
  $content.appendChild(el('div', { class: 'card muted', text: 'Подключаемся к чату...' }));
  const startapp =
    startappOverride ||
    tg?.initDataUnsafe?.start_param ||
    new URLSearchParams(window.location.search).get('startapp') ||
    '';

  try {
    const qs = startapp ? `?startapp=${encodeURIComponent(startapp)}` : '';
    const data = await apiJson(`/api/v1/bootstrap${qs}`);

    if (Array.isArray(data.chats)) {
      renderChatPicker(data.chats);
      return;
    }

    state.chatId = data.chat_id;
    state.chatTitle = data.chat_title || 'Групповой чат';
    state.isAdmin = Boolean(data.is_admin);
    state.archiveTexts = Boolean(data.archive_texts);
    state.profanityFilter = Boolean(data.quiz_profanity_filter);
    state.optedOut = Boolean(data.quiz_opted_out);
    if (data.modules) state.modules = data.modules;

    if (data.tab === 'stats') state.activeTab = 'stats';
    else if (data.tab === 'quiz' || data.tab === 'play') {
      state.activeTab = 'play';
      state.playSub = data.tab === 'quiz' ? 'quiz' : 'games';
    } else if (data.tab === 'quotes') state.activeTab = 'quotes';
    else if (data.tab === 'admin' && state.isAdmin) {
      state.activeTab = 'more';
      state.moreSub = 'admin';
    } else if (data.tab === 'more' || data.tab === 'admin') {
      state.activeTab = 'more';
      state.moreSub = 'privacy';
    } else state.activeTab = 'home';

    $title.textContent = state.chatTitle;
    $sub.textContent = state.isAdmin ? 'Администратор чата' : 'Участник чата';
    $tabs.classList.remove('hidden');
    $btnSettings.classList.remove('hidden');
    syncTabs();
    renderActiveTab();
  } catch (err) {
    clear($content);
    $content.appendChild(
      el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: 'Не удалось открыть приложение' }),
        el('div', { class: 'muted', text: err.message }),
      ])
    );
  }
}

function renderChatPicker(chats) {
  $title.textContent = 'Выберите чат';
  $sub.textContent = 'Ваши групповые чаты со Словоботом';
  $tabs.classList.add('hidden');
  $subTabs.classList.add('hidden');
  $btnSettings.classList.add('hidden');
  clear($content);

  if (!chats.length) {
    $content.appendChild(
      el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: 'Пока нет доступных чатов' }),
        el('div', {
          class: 'muted',
          text: 'Отправьте /app в любой группе, где добавлен Словобот.',
        }),
      ])
    );
    return;
  }

  const card = el('div', { class: 'card' });
  for (const chat of chats) {
    card.appendChild(
      el(
        'button',
        {
          class: 'btn secondary',
          style: 'margin-bottom:8px;text-align:left',
          text: `💬 ${chat.title}`,
          onClick: () => {
            haptic('impact', 'light');
            bootstrap(chat.startapp);
          },
        },
        []
      )
    );
  }
  $content.appendChild(card);
}

function syncTabs() {
  document.querySelectorAll('.nav-btn').forEach((btn) => {
    const active = btn.dataset.tab === state.activeTab;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-selected', active ? 'true' : 'false');
  });
}

function setSubTabs(items) {
  clear($subTabs);
  if (!items || !items.length) {
    $subTabs.classList.add('hidden');
    return;
  }
  $subTabs.classList.remove('hidden');
  for (const item of items) {
    $subTabs.appendChild(
      el('button', {
        class: `pill${item.active ? ' active' : ''}`,
        type: 'button',
        text: item.label,
        onClick: item.onClick,
      })
    );
  }
}

function renderActiveTab() {
  ++state.viewGen;
  revokeBlobs();
  closePreviewSheet();
  setSubTabs(null);
  if (state.activeTab === 'home') {
    renderHomeTab();
  } else if (state.activeTab === 'stats') {
    renderStatsHubTab();
  } else if (state.activeTab === 'play') {
    renderPlayHubTab();
  } else if (state.activeTab === 'quotes') {
    renderQuotesTab();
  } else {
    renderMoreTab();
  }
}

// ============================================================================
// TAB 1: GUESS THE QUOTE
// ============================================================================
const QUIZ_MODES = [
  { id: 'daily', label: '🔥 Цитата дня' },
  { id: 'party_all', label: '🎲 Пати' },
  { id: 'party_gold', label: '🏆 Золотой фонд' },
  { id: 'party_fresh', label: '✨ Свежак' },
  { id: 'party_old', label: '🏺 Археология' },
];

function renderQuizTab() {
  clear($content);

  const pills = el('div', { class: 'pills' });
  for (const m of QUIZ_MODES) {
    pills.appendChild(
      el('button', {
        class: `pill${state.quizView === 'play' && state.quizMode === m.id ? ' active' : ''}`,
        text: m.label,
        onClick: () => {
          haptic('impact', 'light');
          if (state.quizView === 'play' && state.session?.finished) state.session = null;
          state.quizMode = m.id;
          state.quizView = 'play';
          renderQuizTab();
        },
      })
    );
  }
  pills.appendChild(
    el('button', {
      class: `pill${state.quizView === 'board' ? ' active' : ''}`,
      text: '🏆 Рейтинг',
      onClick: () => {
        haptic('impact', 'light');
        state.quizView = 'board';
        renderQuizTab();
      },
    })
  );
  $content.appendChild(pills);

  if (state.quizView === 'settings') {
    renderQuizSettings();
  } else if (state.quizView === 'board') {
    renderQuizLeaderboard('day');
  } else if (state.session?.mode === state.quizMode) {
    $content.appendChild(el('div', { id: 'quiz-stage' }));
    renderQuizStage(state.session);
  } else {
    startQuiz(state.quizMode);
  }
}

async function startQuiz(mode) {
  state.session = null;
  const gen = ++state.viewGen;
  const stage = el('div', { id: 'quiz-stage' }, [
    el('div', { class: 'card muted', text: 'Подбираем цитаты чата...' }),
  ]);
  const old = document.getElementById('quiz-stage');
  if (old) old.replaceWith(stage);
  else $content.appendChild(stage);

  // Each Party start creates a round on the server, even if its tab was closed.
  if (state.quizStart?.mode !== mode) {
    state.quizStart = {
      mode,
      request: apiJson('/api/v1/quiz/start', {
        method: 'POST',
        body: { chat_id: state.chatId, mode },
      }),
    };
  }
  const start = state.quizStart;
  try {
    const data = await start.request;
    if (gen !== state.viewGen) return;
    state.session = data;
    renderQuizStage(data);
  } catch (err) {
    if (state.quizStart === start) state.quizStart = null;
    if (gen !== state.viewGen) return;
    clear(stage);
    stage.appendChild(
      el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: 'Пока не хватает цитат' }),
        el('div', { class: 'muted', text: err.message }),
      ])
    );
  } finally {
    if (gen === state.viewGen && state.quizStart === start) state.quizStart = null;
  }
}

function renderQuizStage(sess) {
  const stage = document.getElementById('quiz-stage');
  if (!stage) return;
  revokeBlobs();
  clear(stage);

  if (sess.finished) {
    const card = el('div', { class: 'card' }, [
      el('div', {
        class: 'card-title',
        text: sess.mode === 'daily' ? '🎉 Цитата дня пройдена!' : '🏁 Раунд завершен!',
      }),
      el('div', { class: 'grid-emoji', text: sess.result_grid || '' }),
      el('div', {
        style: 'text-align:center;font-size:20px;font-weight:800;margin-bottom:12px',
        text: `Счет: ${sess.score} очк.`,
      }),
      el('button', {
        class: 'btn',
        text: '📤 Поделиться в чат',
        onClick: () => shareQuizResult(sess.session_id),
      }),
      el('div', { class: 'btn-row' }, [
        el('button', {
          class: 'btn secondary',
          text: '🎲 Сыграть в Пати',
          onClick: () => {
            state.session = null;
            state.quizMode = 'party_all';
            state.quizView = 'play';
            renderQuizTab();
          },
        }),
        el('button', {
          class: 'btn secondary',
          text: '🏆 Рейтинг дня',
          onClick: () => {
            state.quizView = 'board';
            renderQuizTab();
          },
        }),
      ]),
    ]);
    stage.appendChild(card);
    return;
  }

  const isParty = sess.mode !== 'daily';
  const hudRight = isParty
    ? `❤️ ${sess.lives} · ${sess.score} очк.`
    : `🔥 ${sess.streak} · ${sess.score} очк.`;

  const card = el('div', { class: 'card' });
  card.appendChild(
    el('div', { class: 'hud' }, [
      el('span', { text: `Вопрос ${sess.question_index + 1} из ${sess.total_questions}` }),
      el('span', { text: hudRight }),
    ])
  );

  const imgPlaceholder = el('div', { class: 'muted', text: 'Рендерим карточку...' });
  const img = el('img', { class: 'quote-img hidden', alt: 'Цитата чата' });
  const imgWrap = el('div', { class: 'quote-img-wrap' }, [imgPlaceholder, img]);
  card.appendChild(imgWrap);

  const revealSlot = el('div');
  card.appendChild(revealSlot);

  const grid = el('div', { class: 'options-grid' });
  const btnMap = new Map();
  const eliminatedIds = new Set(sess.eliminated_option_ids);
  let answered = false;
  const isQuizVisible = () =>
    state.activeTab === 'play' && state.playSub === 'quiz' && state.quizView === 'play';

  for (const opt of sess.options || []) {
    const btn = el(
      'button',
      {
        class: `opt-btn${eliminatedIds.has(opt.id) ? ' eliminated' : ''}`,
        type: 'button',
        disabled: true,
        onClick: async () => {
          if (answered || state.quizAnswering === sess) return;
          state.quizAnswering = sess;
          answered = true;
          haptic('impact', 'medium');
          btnMap.forEach((b) => (b.disabled = true));
          hintBtn.disabled = true;

          try {
            const res = await apiJson('/api/v1/quiz/answer', {
              method: 'POST',
              body: {
                session_id: sess.session_id,
                question_index: sess.question_index,
                option_id: opt.id,
              },
            });
            if (state.session !== sess) return;
            const updated = {
              ...sess,
              ...res.next_question,
              finished: res.finished,
              score: res.score,
              streak: res.streak,
              lives: res.lives,
              result_grid: res.result_grid,
              eliminated_option_ids: undefined,
            };
            state.session = updated;
            if (!revealSlot.isConnected) {
              if (isQuizVisible()) renderQuizStage(updated);
              return;
            }
            haptic('notification', res.correct ? 'success' : 'error');
            const correctBtn = btnMap.get(res.correct_option_id);
            if (correctBtn) correctBtn.classList.add('correct');
            if (!res.correct) btn.classList.add('wrong');

            const rev = el('div', { class: `reveal ${res.correct ? 'ok' : 'bad'}` }, [
              el('div', {
                style: 'font-weight:700;margin-bottom:4px',
                text: res.correct
                  ? `✅ Верно! +${res.points_earned} очк.`
                  : `❌ Это был ${res.author_name}`,
              }),
              el('div', {
                class: 'muted',
                text: `${res.author_name}${res.message_date ? ` · ${res.message_date}` : ''}`,
              }),
            ]);
            if (res.message_link) {
              rev.appendChild(
                el('button', {
                  class: 'btn secondary',
                  style: 'margin-top:8px;padding:7px 10px;font-size:13px',
                  text: 'К сообщению в чате ↗',
                  onClick: () => tg?.openTelegramLink?.(res.message_link),
                })
              );
            }
            rev.appendChild(
              el('button', {
                class: 'btn',
                style: 'margin-top:8px',
                text: res.finished ? 'Посмотреть итоги ->' : 'Следующая цитата ->',
                onClick: () => renderQuizStage(updated),
              })
            );
            revealSlot.appendChild(rev);
          } catch (err) {
            if (state.session !== sess) return;
            answered = false;
            if (revealSlot.isConnected) {
              btnMap.forEach((b, id) => {
                if (!eliminatedIds.has(id)) b.disabled = false;
              });
              if (!eliminatedIds.size && state.quizHinting !== sess) hintBtn.disabled = false;
            } else if (isQuizVisible()) {
              renderQuizStage(sess);
            }
            showToast(err.message);
          } finally {
            if (state.quizAnswering === sess) state.quizAnswering = null;
          }
        },
      },
      [
        el('span', { class: `avatar c${opt.color_idx}`, text: opt.initials }),
        el('span', { text: opt.name }),
      ]
    );
    btnMap.set(opt.id, btn);
    grid.appendChild(btn);
  }
  card.appendChild(grid);

  const hintBtn = el('button', {
    class: 'btn secondary',
    type: 'button',
    disabled: true,
    text: '💡 Подсказка 50/50 (-35 очк.)',
    onClick: async () => {
      if (state.quizHinting === sess || state.quizAnswering === sess) return;
      state.quizHinting = sess;
      hintBtn.disabled = true;
      haptic('impact', 'light');
      try {
        const res = await apiJson('/api/v1/quiz/hint', {
          method: 'POST',
          body: { session_id: sess.session_id, question_index: sess.question_index },
        });
        if (state.session !== sess) return;
        sess.eliminated_option_ids = res.eliminated_option_ids;
        if (!hintBtn.isConnected && isQuizVisible()) {
          renderQuizStage(sess);
          return;
        }
        for (const id of sess.eliminated_option_ids || []) {
          eliminatedIds.add(id);
          const b = btnMap.get(id);
          if (b) {
            b.disabled = true;
            b.classList.add('eliminated');
          }
        }
        showToast('Убраны 2 лишних варианта (-35 к очкам за этот вопрос).');
      } catch (err) {
        if (state.session !== sess) return;
        if (state.quizAnswering !== sess) {
          if (hintBtn.isConnected) hintBtn.disabled = false;
          else if (isQuizVisible()) renderQuizStage(sess);
        }
        showToast(err.message);
      } finally {
        if (state.quizHinting === sess) state.quizHinting = null;
      }
    },
  });
  card.appendChild(hintBtn);
  stage.appendChild(card);

  const loadCard = () => {
    loadAuthImage(
      sess.card_url,
      img,
      imgPlaceholder,
      () => {
        if (!answered && state.quizAnswering !== sess) {
          btnMap.forEach((b, id) => {
            if (!eliminatedIds.has(id)) b.disabled = false;
          });
          if (!eliminatedIds.size && state.quizHinting !== sess) hintBtn.disabled = false;
        }
      },
      () => {
        const retry = el('button', {
          class: 'btn secondary',
          style: 'margin-top:8px',
          text: '🔄 Повторить загрузку карточки',
          onClick: () => {
            retry.remove();
            imgPlaceholder.textContent = 'Рендерим карточку...';
            loadCard();
          },
        });
        imgWrap.appendChild(retry);
      }
    );
  };
  loadCard();
}

async function shareQuizResult(sessionId) {
  haptic('impact', 'light');
  try {
    const res = await apiJson('/api/v1/quiz/share', {
      method: 'POST',
      body: { session_id: sessionId },
    });
    if (tg?.shareMessage) {
      tg.shareMessage(res.prepared_message_id);
    } else {
      showToast('Карточка готова (откройте в новом клиенте Telegram для shareMessage).');
    }
  } catch (err) {
    showToast(err.message);
  }
}

async function renderQuizLeaderboard(period) {
  const gen = ++state.viewGen;
  const stage = el('div', { id: 'quiz-stage' }, [
    el('div', { class: 'card muted', text: 'Загружаем рейтинг...' }),
  ]);
  const old = document.getElementById('quiz-stage');
  if (old) old.replaceWith(stage);
  else $content.appendChild(stage);

  try {
    const data = await apiJson(
      `/api/v1/quiz/leaderboard?chat_id=${state.chatId}&period=${encodeURIComponent(period)}`
    );
    if (gen !== state.viewGen) return;
    clear(stage);

    const pRow = el('div', { class: 'pills' });
    for (const [id, lbl] of [
      ['day', 'Сегодня'],
      ['week', '7 дней'],
      ['all', 'Все время'],
    ]) {
      pRow.appendChild(
        el('button', {
          class: `pill${period === id ? ' active' : ''}`,
          text: lbl,
          onClick: () => renderQuizLeaderboard(id),
        })
      );
    }
    stage.appendChild(pRow);

    const card = el('div', { class: 'card' }, [
      el('div', {
        class: 'card-title',
        text: `🏆 Лидеры викторины · Ваша серия: ${data.my_streak} дн.`,
      }),
    ]);

    if (!data.rows.length) {
      card.appendChild(el('div', { class: 'muted', text: 'За этот период еще никто не сыграл.' }));
    } else {
      for (const r of data.rows) {
        card.appendChild(
          el('div', { class: 'list-row' }, [
            el('span', { text: `${r.rank}. ${r.name}` }),
            el('span', {
              class: 'muted',
              text: `${r.score} очк. (${r.correct_count}/${r.total_count})${r.result_grid ? ` ${r.result_grid}` : ''}`,
            }),
          ])
        );
      }
    }
    stage.appendChild(card);
  } catch (err) {
    clear(stage);
    stage.appendChild(el('div', { class: 'card muted', text: err.message }));
  }
}

function renderQuizSettings() {
  const stage = el('div', { id: 'quiz-stage' });
  const old = document.getElementById('quiz-stage');
  if (old) old.replaceWith(stage);
  else $content.appendChild(stage);

  const card = el('div', { class: 'card' }, [
    el('div', { class: 'card-title', text: '⚙️ Настройки викторины' }),
  ]);

  const optOutBtn = el('button', {
    class: 'pill',
    text: state.optedOut ? 'Скрыты (включить)' : 'Участвуют (скрыть)',
    onClick: async () => {
      try {
        const res = await apiJson('/api/v1/quiz/optout', {
          method: 'POST',
          body: { chat_id: state.chatId, opted_out: !state.optedOut },
        });
        state.optedOut = res.opted_out;
        optOutBtn.textContent = state.optedOut ? 'Скрыты (включить)' : 'Участвуют (скрыть)';
        showToast(state.optedOut ? 'Ваши цитаты скрыты из игры.' : 'Вы снова в игре!');
      } catch (err) {
        showToast(err.message);
      }
    },
  });
  card.appendChild(
    el('div', { class: 'toggle-row' }, [
      el('div', {}, [
        el('div', { style: 'font-weight:600', text: 'Мои цитаты в игре' }),
        el('div', { class: 'muted', text: 'Можно также переключить командой /quiz_off' }),
      ]),
      optOutBtn,
    ])
  );

  if (state.isAdmin) {
    const profBtn = el('button', {
      class: 'pill',
      text: state.profanityFilter ? 'Вкл' : 'Выкл',
      onClick: async () => {
        try {
          const res = await apiJson('/api/v1/quiz/settings', {
            method: 'POST',
            body: { chat_id: state.chatId, quiz_profanity_filter: !state.profanityFilter },
          });
          state.profanityFilter = res.quiz_profanity_filter;
          profBtn.textContent = state.profanityFilter ? 'Вкл' : 'Выкл';
          showToast('Настройка фильтра мата сохранена.');
        } catch (err) {
          showToast(err.message);
        }
      },
    });
    card.appendChild(
      el('div', { class: 'toggle-row' }, [
        el('div', {}, [
          el('div', { style: 'font-weight:600', text: 'Фильтр мата (админ)' }),
          el('div', { class: 'muted', text: 'Исключать сообщения с матом из вопросов' }),
        ]),
        profBtn,
      ])
    );
  }

  card.appendChild(
    el('button', {
      class: 'btn secondary',
      style: 'margin-top:12px',
      text: '<- Вернуться к игре',
      onClick: () => {
        state.quizView = 'play';
        renderQuizTab();
      },
    })
  );
  stage.appendChild(card);
}

// ============================================================================
// TAB 2: STATS / WRAPPED
// ============================================================================
async function renderStatsTab() {
  clear($content);

  const pills = el('div', { class: 'pills' });
  for (const [id, lbl] of [
    ['today', 'Сегодня'],
    ['7d', '7 дней'],
    ['30d', '30 дней'],
    ['all', 'Все время'],
  ]) {
    pills.appendChild(
      el('button', {
        class: `pill${state.statsPeriod === id ? ' active' : ''}`,
        text: lbl,
        onClick: () => {
          haptic('impact', 'light');
          state.statsPeriod = id;
          renderStatsTab();
        },
      })
    );
  }
  $content.appendChild(pills);

  const body = el('div', {}, [el('div', { class: 'card muted', text: 'Загружаем статистику...' })]);
  $content.appendChild(body);

  try {
    const [overview, heatmap, me] = await Promise.all([
      apiJson(`/api/v1/stats/overview?chat_id=${state.chatId}&period=${state.statsPeriod}`),
      apiJson(`/api/v1/stats/heatmap?chat_id=${state.chatId}`),
      apiJson(`/api/v1/stats/me?chat_id=${state.chatId}`),
    ]);
    clear(body);

    // 1. Personal Card
    if (me.has_data) {
      const meCard = el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: '👤 Ваша карточка чата' }),
      ]);
      const ph = el('div', { class: 'muted', text: 'Собираем PNG-карточку...' });
      const img = el('img', { class: 'quote-img hidden', alt: 'Личная карточка' });
      meCard.appendChild(el('div', { class: 'quote-img-wrap' }, [ph, img]));
      loadAuthImage(me.card_url, img, ph);
      meCard.appendChild(
        el('button', {
          class: 'btn',
          text: '📤 Поделиться статистикой',
          onClick: async () => {
            try {
              const res = await apiJson('/api/v1/stats/me/share', {
                method: 'POST',
                body: { chat_id: state.chatId },
              });
              if (tg?.shareMessage) tg.shareMessage(res.prepared_message_id);
              else showToast('Карточка готова для отправки.');
            } catch (err) {
              showToast(err.message);
            }
          },
        })
      );
      body.appendChild(meCard);
    }

    // 2. KPI Summary
    const s = overview.summary;
    const kpiCard = el('div', { class: 'card' }, [
      el('div', { class: 'card-title', text: '📊 Сводка чата' }),
      el('div', { class: 'kpi-grid' }, [
        kpiBox(s.total_messages, 'Сообщений'),
        kpiBox(s.stickers, 'Стикеров'),
        kpiBox(s.photos, 'Фото'),
        kpiBox(s.gifs, 'GIF'),
        kpiBox(s.videos, 'Видео'),
        kpiBox(s.voices, 'Голосовых'),
      ]),
    ]);
    body.appendChild(kpiCard);

    // 3. Activity Heatmap (7x24)
    const hmCard = el('div', { class: 'card' }, [
      el('div', { class: 'card-title', text: `🔥 Активность по часам (${heatmap.timezone})` }),
    ]);
    const hmGrid = el('div', { class: 'heatmap' });
    const dayLabels = ['Пн', 'Вт', 'Ср', 'Чт', 'Пт', 'Сб', 'Вс'];
    const maxVal = Math.max(1, heatmap.max || 1);
    for (let d = 0; d < 7; d++) {
      hmGrid.appendChild(el('div', { class: 'hm-lbl', text: dayLabels[d] }));
      for (let h = 0; h < 24; h++) {
        const v = (heatmap.grid?.[d]?.[h] || 0) / maxVal;
        const opacity = v === 0 ? 0.08 : (0.18 + v * 0.82).toFixed(2);
        const cell = el('div', {
          class: 'hm-cell',
          title: `${dayLabels[d]} ${String(h).padStart(2, '0')}:00: ${heatmap.grid?.[d]?.[h] || 0}`,
        });
        cell.style.opacity = opacity;
        hmGrid.appendChild(cell);
      }
    }
    hmCard.appendChild(hmGrid);
    body.appendChild(hmCard);

    // 4. Top Members
    if (overview.top_members?.length) {
      const mCard = el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: '👥 Топ участников' }),
      ]);
      for (const m of overview.top_members) {
        mCard.appendChild(
          el('div', { class: 'list-row' }, [
            el('span', { text: `${m.rank}. ${m.name}` }),
            el('span', { class: 'muted', text: `${m.messages}` }),
          ])
        );
      }
      body.appendChild(mCard);
    }

    // 5. Top Words
    if (overview.top_words?.length) {
      const wCard = el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: '🔤 Частые слова' }),
        el(
          'div',
          { class: 'chips' },
          overview.top_words.map((w) => el('span', { class: 'chip', text: `${w.word} · ${w.count}` }))
        ),
      ]);
      body.appendChild(wCard);
    }

    // 6. Reputation Top
    if (overview.reputation_top?.length) {
      const rCard = el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: '👍 Топ репутации' }),
      ]);
      for (const r of overview.reputation_top) {
        const sign = Number(r.balance) > 0 ? '+' : '';
        rCard.appendChild(
          el('div', { class: 'list-row' }, [
            el('span', { text: `${r.rank}. ${r.name}` }),
            el('span', { class: 'muted', text: `${sign}${r.balance}` }),
          ])
        );
      }
      body.appendChild(rCard);
    }

    // 7. Category Word Rankings (#14)
    const catCard = el('div', { class: 'card' });
    const catList = el('div', { class: 'muted', text: 'Загрузка...' });
    let activeCat = 'slang';
    const loadCat = async (cat) => {
      activeCat = cat;
      clear(catList);
      catList.appendChild(el('div', { class: 'muted', text: 'Загрузка...' }));
      try {
        const res = await apiJson(
          `/api/v1/stats/categories?chat_id=${state.chatId}&category=${encodeURIComponent(cat)}&period=${encodeURIComponent(state.statsPeriod === 'today' ? '7d' : state.statsPeriod)}`
        );
        clear(catList);
        if (typeof res.chat_pct === 'number' && (res.total_words ?? 0) > 0) {
          catList.appendChild(
            el('div', {
              class: 'muted',
              text: `По чату: ${res.chat_pct}% (${res.total_swears ?? 0} из ${res.total_words ?? 0} слов)`,
              style: 'margin-bottom:6px;font-size:12px;',
            })
          );
        }
        if (!res.leaders?.length) {
          catList.appendChild(el('div', { class: 'muted', text: 'Пока нет совпадений за период.' }));
        } else {
          for (const row of res.leaders) {
            const metricText =
              typeof row.pct === 'number'
                ? `${row.count} (${row.pct}%${row.tier ? ' · ' + row.tier : ''})`
                : String(row.count);
            catList.appendChild(
              el('div', { class: 'list-row' }, [
                el('span', { text: `${row.rank}. ${row.name}` }),
                el('span', { class: 'muted', text: metricText }),
              ])
            );
          }
        }
      } catch (e) {
        clear(catList);
        catList.appendChild(el('div', { class: 'muted', text: e.message }));
      }
    };
    const catBtns = [
      ['slang', '⚡ Сленг'],
      ['mat', '🤬 Мат'],
      ['toxic', '☣️ Токсик'],
    ].map(([id, label]) =>
      el('button', {
        class: id === activeCat ? 'pill active' : 'pill',
        type: 'button',
        text: label,
        onClick: (ev) => {
          haptic('impact', 'light');
          for (const b of ev.currentTarget.parentElement.children) b.classList.remove('active');
          ev.currentTarget.classList.add('active');
          loadCat(id);
        },
      })
    );
    catCard.appendChild(el('div', { class: 'card-title', text: '🏷 Рейтинги категорий' }));
    catCard.appendChild(el('div', { class: 'pills' }, catBtns));
    catCard.appendChild(catList);
    body.appendChild(catCard);
    loadCat(activeCat);
  } catch (err) {
    clear(body);
    body.appendChild(el('div', { class: 'card muted', text: err.message }));
  }
}

function kpiBox(val, lbl) {
  return el('div', { class: 'kpi' }, [
    el('div', { class: 'kpi-val', text: String(val ?? 0) }),
    el('div', { class: 'kpi-lbl', text: lbl }),
  ]);
}

// ============================================================================
// PREVIEW SHEET (Confirm before publishing to group chat)
// ============================================================================
const $sheet = document.getElementById('preview-sheet');
const $sheetTitle = document.getElementById('sheet-title');
const $sheetBody = document.getElementById('sheet-body');
const $sheetConfirm = document.getElementById('sheet-confirm');
const $sheetCancel = document.getElementById('sheet-cancel');

function openPreviewSheet(title, previewText, onConfirm) {
  state.pendingPublish = onConfirm;
  $sheetTitle.textContent = title;
  $sheetBody.textContent = previewText;
  $sheet.classList.remove('hidden');
  try {
    tg?.BackButton?.show();
  } catch (_) {}
}

function closePreviewSheet() {
  state.pendingPublish = null;
  $sheet.classList.add('hidden');
  try {
    tg?.BackButton?.hide();
  } catch (_) {}
}

$sheetCancel.addEventListener('click', () => {
  haptic('impact', 'light');
  closePreviewSheet();
});

$sheet.addEventListener('click', (e) => {
  if (e.target === $sheet) closePreviewSheet();
});

document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && !$sheet.classList.contains('hidden')) closePreviewSheet();
});

$sheetConfirm.addEventListener('click', async () => {
  const fn = state.pendingPublish;
  if (!fn) return;
  $sheetConfirm.disabled = true;
  $sheetConfirm.textContent = 'Отправка...';
  try {
    await fn();
  } finally {
    $sheetConfirm.disabled = false;
    $sheetConfirm.textContent = 'Опубликовать в чат';
    closePreviewSheet();
  }
});

try {
  tg?.BackButton?.onClick(() => closePreviewSheet());
} catch (_) {}

function formatDurationRu(secs) {
  const s = Math.max(0, Number(secs || 0));
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d} дн ${h} ч`;
  if (h > 0) return `${h} ч ${m} мин`;
  return `${m} мин`;
}

function pluralRu(n, one, few, many) {
  const m = n % 10;
  const h = n % 100;
  if (m === 1 && h !== 11) return one;
  if (m >= 2 && m <= 4 && (h < 10 || h >= 20)) return few;
  return many;
}

// ============================================================================
// TAB 1: HOME (Today HUD)
// ============================================================================
async function renderHomeTab() {
  const gen = ++state.viewGen;
  clear($content);
  $content.appendChild(
    el('div', { class: 'hero-hud' }, [
      el('img', { class: 'hero-mascot', src: '/assets/mascot-hero.webp', alt: 'Словобот' }),
      el('div', {}, [
        el('div', { class: 'card-title', text: 'Сводка дня' }),
        el('div', { class: 'muted', text: 'Все события чата, игры и настройки в одном месте.' }),
      ]),
    ])
  );
  const holder = el('div', { class: 'card muted', text: 'Загружаем сводку...' });
  $content.appendChild(holder);

  try {
    const data = await apiJson(`/api/v1/chats/${state.chatId}/today`);
    if (gen !== state.viewGen) return;
    holder.remove();

    const grid = el('div', { class: 'hud-grid' }, [
      hudTile('/assets/badge-daily.webp', 'Игры дня', data.human_today || data.pidor_today ? `${data.human_today ? '👑 ' + data.human_today : ''} ${data.pidor_today ? '🌈 ' + data.pidor_today : ''}`.trim() : 'Еще не разыграны'),
      hudTile('/assets/badge-crown.webp', 'Корона токсика', data.toxic_holder || 'Свободна'),
      hudTile('/assets/badge-shield.webp', 'Без мата', `Держатся: ${data.active_nomat}`),
      hudTile('/assets/badge-quote.webp', 'Стикерпаки', `Паков: ${data.packs_count}`),
    ]);
    $content.appendChild(grid);

    $content.appendChild(
      el('div', { class: 'card' }, [
        el('div', { class: 'card-title', text: `📊 Сегодня сообщений: ${data.messages_today}` }),
        el('div', { style: 'display:grid;grid-template-columns:1fr 1fr;gap:8px;margin-top:10px' }, [
          el('button', {
            class: 'btn',
            type: 'button',
            text: '🎮 Квиз',
            onClick: () => {
              haptic('impact', 'light');
              state.activeTab = 'play';
              state.playSub = 'quiz';
              syncTabs();
              renderActiveTab();
            },
          }),
          el('button', {
            class: 'btn secondary',
            type: 'button',
            text: '😂 Анекдот в чат',
            onClick: () => {
              haptic('impact', 'light');
              openPreviewSheet(
                'Отправить анекдот в чат?',
                'Бот опубликует случайный анекдот в групповой чат с вашей подписью. Если никто не отреагирует, пост удалится через 7 минут.',
                async () => {
                  try {
                    const res = await apiJson(`/api/v1/chats/${state.chatId}/publish`, {
                      method: 'POST',
                      body: { action: 'anek' },
                    });
                    haptic('notify', 'success');
                    showToast(res.message || 'Опубликовано в чат');
                  } catch (e) {
                    showToast(e.message);
                  }
                }
              );
            },
          }),
        ]),
      ])
    );
  } catch (err) {
    if (gen !== state.viewGen) return;
    holder.textContent = err.message;
  }
}

function hudTile(iconSrc, title, val) {
  return el('div', { class: 'hud-tile' }, [
    el('div', { class: 'hud-tile-head' }, [
      el('img', { class: 'hud-badge', src: iconSrc, alt: '' }),
      el('div', { class: 'hud-tile-title', text: title }),
    ]),
    el('div', { class: 'hud-tile-val', text: val }),
  ]);
}

function renderStatsHubTab() {
  const gen = ++state.viewGen;
  setSubTabs([
    {
      label: '📊 Активность',
      active: state.statsSub === 'overview',
      onClick: () => {
        haptic('impact', 'light');
        state.statsSub = 'overview';
        renderStatsHubTab();
      },
    },
    {
      label: '⭐️ Репутация',
      active: state.statsSub === 'reputation',
      onClick: () => {
        haptic('impact', 'light');
        state.statsSub = 'reputation';
        renderStatsHubTab();
      },
    },
  ]);
  if (state.statsSub === 'reputation') {
    clear($content);
    if (!state.modules.reputation) {
      $content.appendChild(el('div', { class: 'card' }, [emptyBox('Модуль «Репутация» выключен в этом чате.')]));
      return;
    }
    renderReputationSubTab(gen);
  } else {
    if (!state.modules.stats) {
      clear($content);
      $content.appendChild(el('div', { class: 'card' }, [emptyBox('Модуль «Статистика» выключен в этом чате.')]));
      return;
    }
    renderStatsTab();
  }
}

async function renderReputationSubTab(gen) {
  const card = el('div', { class: 'card muted', text: 'Загружаем рейтинг...' });
  $content.appendChild(card);
  try {
    const data = await apiJson(`/api/v1/chats/${state.chatId}/reputation`);
    if (gen !== state.viewGen || !card.isConnected) return;
    clear(card);
    card.className = 'card';
    card.appendChild(el('div', { class: 'card-title', text: '⭐️ Топ репутации чата' }));
    if (!data.leaders || !data.leaders.length) {
      card.appendChild(emptyBox('Пока никто не оценивал сообщения. Ответьте «+» или 👍 в чате.'));
      return;
    }
    data.leaders.forEach((row, idx) => {
      card.appendChild(
        el('div', { class: 'list-row' }, [
          el('span', { text: `${idx + 1}. ${row.name}` }),
          el('strong', { text: String(row.balance) }),
        ])
      );
    });
  } catch (err) {
    if (gen !== state.viewGen || !card.isConnected) return;
    card.textContent = err.message;
  }
}

function renderDailyJoinBanner() {
  if (!state.modules.daily || state.dailyBannerDismissed) return;
  const gen = state.viewGen;
  const slot = el('div', { id: 'daily-join-banner' });
  $content.insertBefore(slot, $content.firstChild);
  (async () => {
    try {
      const data = await apiJson(`/api/v1/chats/${state.chatId}/games`);
      if (gen !== state.viewGen || !slot.isConnected) return;
      if (
        data.daily_enabled &&
        data.daily_pool_mode === 'reg' &&
        !data.daily_registered &&
        !data.daily_opted_out
      ) {
        const count = data.daily_participants_count || 0;
        let joinBtn;
        slot.appendChild(
          el('div', { class: 'card' }, [
            el('div', { class: 'card-title', text: 'Игры дня в этом чате' }),
            el('div', {
              class: 'muted',
              text: `В пуле: ${count} ${pluralRu(count, 'участник', 'участника', 'участников')}. Присоединяйтесь к розыгрышам «Пидор дня» и «Человек дня».`,
            }),
            el('div', { class: 'btn-row' }, [
              (joinBtn = el('button', {
                class: 'btn',
                type: 'button',
                text: '🙋 Участвовать в 1 клик',
                onClick: async () => {
                  haptic('impact', 'light');
                  joinBtn.disabled = true;
                  try {
                    const res = await apiJson(`/api/v1/chats/${state.chatId}/games/reg`, {
                      method: 'POST',
                      body: { registered: true },
                    });
                    showToast(res.daily_registered ? 'Вы добавлены в список!' : 'Вы вышли из списка.');
                    slot.remove();
                  } catch (e) {
                    joinBtn.disabled = false;
                    showToast(e.message);
                  }
                },
              })),
              el('button', {
                class: 'btn secondary',
                type: 'button',
                text: 'Скрыть',
                onClick: () => {
                  state.dailyBannerDismissed = true;
                  slot.remove();
                },
              }),
            ]),
          ])
        );
      }
    } catch (_) {}
  })();
}

function renderPlayHubTab() {
  const gen = ++state.viewGen;
  setSubTabs([
    {
      label: '🎮 Угадай цитату',
      active: state.playSub === 'quiz',
      onClick: () => {
        haptic('impact', 'light');
        state.playSub = 'quiz';
        renderPlayHubTab();
      },
    },
    {
      label: '🎲 Игры дня и челленджи',
      active: state.playSub === 'games',
      onClick: () => {
        haptic('impact', 'light');
        state.playSub = 'games';
        renderPlayHubTab();
      },
    },
  ]);
  if (state.playSub === 'quiz') {
    if (!state.modules.miniapp) {
      clear($content);
      $content.appendChild(
        el('div', { class: 'card' }, [
          emptyBox('Викторина «Угадай цитату» выключена в настройках чата.'),
        ])
      );
      return;
    }
    renderQuizTab();
    renderDailyJoinBanner();
  } else {
    clear($content);
    if (!state.modules.daily && !state.modules.challenges) {
      $content.appendChild(el('div', { class: 'card' }, [emptyBox('Модули игр и челленджей выключены в этом чате.')]));
      return;
    }
    renderGamesSubTab(gen);
  }
}

async function renderGamesSubTab(gen) {
  const box = el('div', { class: 'card muted', text: 'Загружаем игры...' });
  $content.appendChild(box);
  try {
    const data = await apiJson(`/api/v1/chats/${state.chatId}/games`);
    if (gen !== state.viewGen || !box.isConnected) return;
    box.remove();

    $content.appendChild(
      el('div', { class: 'card' }, [
        el('div', { class: 'hud-tile-head', style: 'margin-bottom:10px' }, [
          el('img', { class: 'hud-badge', src: '/assets/badge-daily.webp', alt: 'Игры дня' }),
          el('div', { class: 'card-title', style: 'margin:0', text: 'Игры дня' }),
        ]),
        el('div', { style: 'display:flex;flex-direction:column;gap:8px' }, [
          el('div', {
            class: 'muted',
            style: 'margin-bottom:2px',
            text: `Режим пула: ${data.daily_pool_mode === 'reg' ? 'По регистрации (/reg)' : 'Активные участники'} · Зарегистрировано: ${data.daily_participants_count || 0}`,
          }),
          (() => {
            const regBtn = el('button', {
              class: `btn${data.daily_registered ? ' secondary' : ''}`,
              type: 'button',
              text: data.daily_registered
                ? '✅ Вы участвуете (выйти)'
                : data.daily_opted_out
                  ? '🙋 Вернуться в игры дня'
                  : '🙋 Участвовать в играх дня',
              onClick: async () => {
                haptic('impact', 'light');
                regBtn.disabled = true;
                try {
                  const res = await apiJson(`/api/v1/chats/${state.chatId}/games/reg`, {
                    method: 'POST',
                    body: { registered: !data.daily_registered },
                  });
                  showToast(res.daily_registered ? 'Вы добавлены в список!' : 'Вы вышли из списка.');
                  renderPlayHubTab();
                } catch (e) {
                  regBtn.disabled = false;
                  showToast(e.message);
                }
              },
            });
            return regBtn;
          })(),
          el('div', { style: 'display:grid;grid-template-columns:1fr 1fr;gap:8px' }, [
            el('button', {
              class: 'btn secondary',
              type: 'button',
              text: '👑 Человек дня',
              onClick: () => {
                openPreviewSheet(
                  'Запустить «Человек дня» в чат?',
                  'Бот проведет розыгрыш и опубликует победителя в групповом чате.',
                  async () => {
                    try {
                      const res = await apiJson(`/api/v1/chats/${state.chatId}/publish`, {
                        method: 'POST',
                        body: { action: 'human' },
                      });
                      showToast(res.message);
                    } catch (e) {
                      showToast(e.message);
                    }
                  }
                );
              },
            }),
            el('button', {
              class: 'btn secondary',
              type: 'button',
              text: '🌈 Пидор дня',
              onClick: () => {
                openPreviewSheet(
                  'Запустить «Пидор дня» в чат?',
                  'Бот проведет розыгрыш и опубликует победителя в групповом чате.',
                  async () => {
                    try {
                      const res = await apiJson(`/api/v1/chats/${state.chatId}/publish`, {
                        method: 'POST',
                        body: { action: 'pidor' },
                      });
                      showToast(res.message);
                    } catch (e) {
                      showToast(e.message);
                    }
                  }
                );
              },
            }),
          ]),
        ]),
      ])
    );

    const nomatCard = el('div', { class: 'card' }, [
      el('div', { class: 'hud-tile-head', style: 'margin-bottom:10px' }, [
        el('img', { class: 'hud-badge', src: '/assets/badge-shield.webp', alt: 'Без мата' }),
        el('div', { class: 'card-title', style: 'margin:0', text: 'Серия «Без мата»' }),
      ]),
      el('button', {
        class: `btn${data.nomat_active ? ' secondary' : ''}`,
        type: 'button',
        disabled: Boolean(data.nomat_active),
        text: data.nomat_active ? '✅ Ваша серия активна' : '🔥 Начать серию «Без мата»',
        onClick: async () => {
          haptic('impact', 'light');
          try {
            await apiJson(`/api/v1/chats/${state.chatId}/games/nomat`, { method: 'POST' });
            showToast('Серия «Без мата» активна!');
            renderPlayHubTab();
          } catch (e) {
            showToast(e.message);
          }
        },
      }),
    ]);
    if (data.nomat_top && data.nomat_top.length) {
      for (const row of data.nomat_top) {
        nomatCard.appendChild(
          el('div', { class: 'list-row' }, [
            el('span', { text: row.name }),
            el('strong', { text: formatDurationRu(row.secs) }),
          ])
        );
      }
    }
    $content.appendChild(nomatCard);
  } catch (err) {
    if (gen !== state.viewGen) return;
    box.textContent = err.message;
  }
}

// ============================================================================
// TAB 4: QUOTES & STICKER PACKS (No archived user messages shown)
// ============================================================================
async function renderQuotesTab() {
  const gen = ++state.viewGen;
  clear($content);
  if (!state.modules.quotes) {
    $content.appendChild(el('div', { class: 'card' }, [emptyBox('Модуль «Цитаты и стикерпаки» выключен в этом чате.')]));
    return;
  }
  const box = el('div', { class: 'card muted', text: 'Загружаем стикерпаки...' });
  $content.appendChild(box);
  try {
    const data = await apiJson(`/api/v1/chats/${state.chatId}/quotes`);
    if (gen !== state.viewGen || !box.isConnected) return;
    box.remove();

    const card = el('div', { class: 'card' }, [
      el('div', { class: 'hud-tile-head', style: 'margin-bottom:10px' }, [
        el('img', { class: 'hud-badge', src: '/assets/badge-quote.webp', alt: '' }),
        el('div', {}, [
          el('div', { class: 'card-title', style: 'margin:0', text: 'Стикерпаки чата' }),
          el('div', { class: 'muted', text: `Всего стикеров: ${data.total_stickers}` }),
        ]),
      ]),
    ]);
    if (!data.packs || !data.packs.length) {
      card.appendChild(emptyBox('У чата пока нет стикерпаков. Ответьте /q на сообщение в чате!'));
    } else {
      for (const pack of data.packs) {
        const safeUrl = typeof pack.url === 'string' && pack.url.startsWith('https://t.me/') ? pack.url : null;
        card.appendChild(
          el('div', { class: 'list-row' }, [
            el('span', { text: `${pack.is_active ? '⭐ ' : ''}${pack.pack_title} (${pack.sticker_count}/120)` }),
            safeUrl
              ? el('button', {
                  class: 'pill',
                  type: 'button',
                  text: 'Открыть ↗',
                  onClick: () => {
                    haptic('impact', 'light');
                    if (tg?.openTelegramLink) tg.openTelegramLink(safeUrl);
                    else window.open(safeUrl, '_blank', 'noopener');
                  },
                })
              : null,
          ])
        );
      }
    }
    $content.appendChild(card);
    $content.appendChild(
      el('div', { class: 'card muted', text: 'Чтобы сделать цитату, ответьте командой /q на любое сообщение прямо в чате.' })
    );
  } catch (err) {
    if (gen !== state.viewGen) return;
    box.textContent = err.message;
  }
}

// ============================================================================
// TAB 5: MORE (Personal Privacy + Full Chat Admin Settings)
// ============================================================================
function renderMoreTab() {
  const gen = ++state.viewGen;
  clear($content);
  const subItems = [
    {
      label: '🔒 Моя приватность',
      active: state.moreSub === 'privacy' || !state.isAdmin,
      onClick: () => {
        haptic('impact', 'light');
        state.moreSub = 'privacy';
        renderMoreTab();
      },
    },
  ];
  if (state.isAdmin) {
    subItems.push({
      label: '⚙️ Админка чата',
      active: state.moreSub === 'admin',
      onClick: () => {
        haptic('impact', 'light');
        state.moreSub = 'admin';
        renderMoreTab();
      },
    });
  }
  setSubTabs(subItems);
  if (state.moreSub === 'admin' && state.isAdmin) {
    renderAdminSettingsSubTab(gen);
  } else {
    renderPrivacySubTab(gen);
  }
}

async function renderPrivacySubTab(gen) {
  const card = el('div', { class: 'card muted', text: 'Загружаем настройки приватности...' });
  $content.appendChild(card);
  try {
    const data = await apiJson(`/api/v1/chats/${state.chatId}/privacy`);
    if (gen !== state.viewGen || !card.isConnected) return;
    clear(card);
    card.className = 'card';
    card.appendChild(el('div', { class: 'card-title', text: '🔒 Ваши данные в этом чате' }));
    card.appendChild(
      el('div', {
        class: 'muted',
        style: 'margin-bottom:12px',
        text: `Архив текстов в чате: ${data.archive_texts ? 'включен' : 'выключен'}. Сохранено ваших текстов: ${data.archived_text_messages}.`,
      })
    );
    card.appendChild(
      toggleRow('Не использовать мои цитаты в викторине', data.quiz_opted_out, async () => {
        const res = await apiJson(`/api/v1/chats/${state.chatId}/privacy/quiz-opt-out`, { method: 'POST' });
        state.optedOut = Boolean(res.quiz_opted_out);
        showToast(state.optedOut ? 'Ваши цитаты скрыты из викторины.' : 'Ваши цитаты снова участвуют.');
      })
    );
    card.appendChild(
      el('button', {
        class: 'btn secondary',
        type: 'button',
        style: 'margin-top:12px;color:var(--bad)',
        text: '🗑 Удалить все мои тексты из архива (/forget_me)',
        onClick: () => {
          const doForget = async () => {
            try {
              const res = await apiJson(`/api/v1/chats/${state.chatId}/privacy/forget-me`, { method: 'POST' });
              haptic('notify', 'success');
              showToast(`Обезличено сообщений: ${res.redacted}`);
              renderMoreTab();
            } catch (e) {
              showToast(e.message);
            }
          };
          if (tg?.showConfirm) {
            tg.showConfirm('Удалить все ваши сохраненные тексты в этом чате?', (ok) => {
              if (ok) doForget();
            });
          } else if (window.confirm('Удалить все ваши сохраненные тексты в этом чате?')) {
            doForget();
          }
        },
      })
    );
    $content.appendChild(
      el('div', { class: 'card muted' }, [
        el('div', { style: 'font-size:13px;line-height:1.45' }, [
          document.createTextNode('Оригинальная идея Словобота и большинства его механик принадлежит '),
          el('a', {
            href: 'https://github.com/LuckyCoders',
            target: '_blank',
            rel: 'noopener noreferrer',
            text: 'LuckyCoders',
          }),
          document.createTextNode('.'),
        ]),
      ])
    );
  } catch (err) {
    if (gen !== state.viewGen) return;
    card.textContent = err.message;
  }
}

async function renderAdminSettingsSubTab(gen) {
  const card = el('div', { class: 'card muted', text: 'Загружаем настройки чата...' });
  $content.appendChild(card);
  try {
    const s = await apiJson(`/api/v1/chats/${state.chatId}/admin/settings`);
    if (gen !== state.viewGen || !card.isConnected) return;
    card.remove();

    const savePatch = async (patch, moduleKey = null) => {
      await apiJson(`/api/v1/chats/${state.chatId}/admin/settings`, {
        method: 'PATCH',
        body: patch,
      });
      if (moduleKey && patch[`module_${moduleKey}`] !== undefined) {
        state.modules[moduleKey] = Boolean(patch[`module_${moduleKey}`]);
      }
      haptic('notify', 'success');
      showToast('Сохранено');
    };

    const modsCard = el('div', { class: 'card' }, [
      el('div', { class: 'card-title', text: '🧩 Модули чата' }),
      toggleRow('Статистика', s.module_stats, (v) => savePatch({ module_stats: v }, 'stats')),
      toggleRow('Репутация и теги', s.module_reputation, (v) => savePatch({ module_reputation: v }, 'reputation')),
      toggleRow('Цитаты и стикерпаки', s.module_quotes, (v) => savePatch({ module_quotes: v }, 'quotes')),
      toggleRow('Игры дня', s.module_daily, (v) => savePatch({ module_daily: v }, 'daily')),
      toggleRow('Челленджи (Токсик, Без мата, Табу)', s.module_challenges, (v) => savePatch({ module_challenges: v }, 'challenges')),
      toggleRow('Анекдоты и мемы', s.module_fun, (v) => savePatch({ module_fun: v }, 'fun')),
      toggleRow('Викторина «Угадай цитату»', s.module_miniapp, (v) => savePatch({ module_miniapp: v }, 'miniapp')),
    ]);
    $content.appendChild(modsCard);

    const behavCard = el('div', { class: 'card' }, [
      el('div', { class: 'card-title', text: '🧹 Очистка, дайджесты и приватность' }),
      toggleRow('Архив текстов сообщений', s.archive_texts, (v) => savePatch({ archive_texts: v })),
      toggleRow('Удалять команды-триггеры (+20с)', s.delete_trigger_commands, (v) => savePatch({ delete_trigger_commands: v })),
      toggleRow('Итоги дня в 21:55', s.daily_summary_enabled, (v) => savePatch({ daily_summary_enabled: v })),
      toggleRow('Недельный дайджест (вс 20:00)', s.weekly_digest_enabled, (v) => savePatch({ weekly_digest_enabled: v })),
      toggleRow('Уведомления репутации', s.rating_enabled, (v) => savePatch({ rating_enabled: v })),
      toggleRow('Хардкор «Без мата»', s.nofuck_hardcore, (v) => savePatch({ nofuck_hardcore: v })),
      toggleRow('Фильтр мата в викторине', s.quiz_profanity_filter, (v) => savePatch({ quiz_profanity_filter: v })),
      toggleRow('Уведомления о релизах', s.release_notifications, (v) => savePatch({ release_notifications: v })),
    ]);
    $content.appendChild(behavCard);
  } catch (err) {
    if (gen !== state.viewGen || !card.isConnected) return;
    card.textContent = err.message;
  }
}

function toggleRow(label, checked, onChange) {
  const input = el('input', {
    class: 'toggle-switch',
    type: 'checkbox',
    checked: Boolean(checked),
    onChange: async (e) => {
      const next = e.target.checked;
      input.disabled = true;
      haptic('impact', 'light');
      try {
        await onChange(next);
      } catch (err) {
        input.checked = !next;
        showToast(err?.message || 'Не удалось сохранить.');
      } finally {
        input.disabled = false;
      }
    },
  });
  return el('label', { class: 'toggle-row' }, [el('span', { text: label }), input]);
}

function emptyBox(text) {
  return el('div', { class: 'empty-box' }, [
    el('img', { src: '/assets/empty-state.webp', alt: '' }),
    el('div', { class: 'muted', text }),
  ]);
}

document.querySelectorAll('.nav-btn').forEach((btn) => {
  btn.addEventListener('click', () => {
    if (btn.dataset.tab === state.activeTab) return;
    haptic('impact', 'light');
    state.activeTab = btn.dataset.tab;
    syncTabs();
    renderActiveTab();
  });
});

$btnSettings.addEventListener('click', () => {
  haptic('impact', 'light');
  state.activeTab = 'more';
  state.moreSub = state.isAdmin ? 'admin' : 'privacy';
  syncTabs();
  renderActiveTab();
});

bootstrap();

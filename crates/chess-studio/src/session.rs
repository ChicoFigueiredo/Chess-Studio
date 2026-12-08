//! Partida local do app: a [`Game`] (Assistido, dois jogadores no mesmo computador), o
//! intérprete de gestos e o relógio monotônico (ADR-0001/0002).
//!
//! Só esta estrutura escreve a Partida. O Bevy lê [`Session::snapshot`] para desenhar e
//! manda intenções (`gesture`, `command`). O instante dos Comandos vem do relógio do app
//! (`Instant`), nunca do domínio. Sem dependência do Bevy além do atributo `Resource`:
//! o fluxo inteiro (ponteiro -> Comando -> Partida) é testável sem janela.
//!
//! **Partida online (ADR-0007).** Quem escreve a Partida online é a sessão do Provedor
//! (`chess_providers::OnlineGameSession`), dona do controlador; a `Session` só a **espelha**
//! ([`Session::mirror_online`]) e nunca chama `Game::handle` nela. Os gestos viram
//! [`OnlineIntent`]s que o serviço online recolhe ([`Session::take_online_intents`]); a
//! intenção enviada aparece no tabuleiro como o Lance feito (peça no destino) até o Provedor
//! confirmar ou recusar.
//!
//! **Modo espectador (#302).** A Partida da Engine online pode ir ao tabuleiro só para ver
//! ([`Session::watch`], em [`spectator`]): a Sessão do usuário fica guardada por baixo, intacta
//! ([`Session::own`]), e volta ao sair. Nenhum gesto vira Lance nem intenção.

mod spectator;
mod study_mode;

pub use study_mode::StudyLine;

use crate::fair_play::{FairPlay, FairPlayLocked, GuardedOpponent};
use crate::new_game::{NewGameConfig, Opponent};
use bevy::prelude::{Resource, Vec3, warn};
use chess_core::{Color, FenError, Move, Piece, Square};
use chess_game::{
    ClockReading, Command, EngineSeat, EventKind, Game, GameSetup, IllegalReason, MadeMove,
    PendingPromotion, PgnOptions, PolicyKind, ProvisionalView, Rejection, ReviewView, Snapshot,
    Timestamp,
};
use chess_input::{DRAG_HEIGHT, GestureEvent, GestureInterpreter, GestureVisual, MoveMethod};
use chess_uci::{EngineConfig, EnginePlayer};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Quanto tempo a mensagem de Lance ilegal fica no painel.
const ILLEGAL_NOTICE: Duration = Duration::from_secs(6);
/// Quanto tempo um aviso da arbitragem fica no painel.
const NOTICE_SECS: Duration = Duration::from_secs(6);

/// Aviso do árbitro (a Política) ao usuário nas Políticas competitivas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// Infração registrada; `ended` se ela encerrou a Partida.
    Infraction {
        count: u8,
        ended: bool,
    },
    ClaimAccepted,
    ClaimRejected,
    /// Retratar recusado: o Lance legal já foi feito (art. 4.7).
    CannotRetract,
    /// Lance recusado pela Obrigação de peça tocada (art. 4.3).
    TouchObligation(Vec<Square>),
    ClaimRightLost,
    ClaimedMoveIllegal,
}

/// Onde a peça deve ser encaixada após um gesto e de onde a animação parte.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettleHint {
    /// Casa canônica da peça depois do Comando (destino do Lance, ou origem se ilegal).
    pub square: Square,
    /// Ponto do mundo onde a peça estava na tela ao soltar.
    pub from: Vec3,
}

/// Último Lance ilegal recusado (para a explicação de erro, UX-04).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IllegalNotice {
    pub from: Square,
    pub to: Square,
    pub reason: IllegalReason,
}

/// Ocorrência ilegal do log, para a revisão (AC-08: fora do histórico legal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IllegalIncident {
    /// Número de meios-lances legais já jogados quando ocorreu.
    pub after_ply: usize,
    pub side: Color,
    pub notice: IllegalNotice,
}

/// O que o jogador pede numa Partida online. Nada muda até o Provedor confirmar (ADR-0007).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnlineIntent {
    /// Lance local: vira intenção enviada, um único envio.
    Play(Move),
    Resign,
    Abort,
    /// Propõe empate (ou aceita a proposta do adversário).
    OfferDraw,
    AcceptDraw,
    DeclineDraw,
    /// Vitória pela ausência do adversário, quando o Provedor permite.
    ClaimVictory,
}

/// A Partida online espelhada no tabuleiro.
#[derive(Debug, Default)]
struct OnlineBoard {
    /// A Partida no banco (a persistência acompanha; quem grava é o serviço online).
    store_id: Option<chess_store::GameId>,
    /// A sessão do Provedor está aberta: os gestos viram intenções.
    live: bool,
    intents: Vec<OnlineIntent>,
    /// Peão na última fileira: a peça é escolhida antes do envio.
    promotion: Option<(Square, Square)>,
}

#[derive(Resource, Debug)]
pub struct Session {
    game: Game,
    snapshot: Snapshot,
    revision: u64,
    started: Instant,
    interpreter: GestureInterpreter,
    always_queen: bool,
    hint: Option<SettleHint>,
    illegal_at: Option<Instant>,
    /// Engine adversária (B9), atrás da Trava de fair play (FP-01); `None` em Partida entre
    /// dois jogadores locais.
    engine: Option<GuardedOpponent>,
    /// Lado da Engine numa Partida reaberta (ou recusada pela Trava de fair play), ainda sem
    /// processo: aguarda `resume_engine`.
    pending_engine: Option<EngineSeat>,
    /// A última recusa da Trava de fair play à Engine adversária (a interface explica).
    engine_locked: Option<FairPlayLocked>,
    illegal: Option<IllegalNotice>,
    /// A explicação "após tentativa" foi pedida para o aviso atual.
    illegal_revealed: bool,
    /// Instante monotônico acumulado de sessões anteriores (Partida retomada): o tempo
    /// dos Eventos nunca anda para trás.
    mono_offset: u64,
    /// Muda quando a Partida é trocada (Nova Partida, FEN); a persistência observa.
    epoch: u64,
    /// Revisão Lance a Lance em curso (somente leitura, DEC-39).
    review: Option<ReviewView>,
    /// A revisão em curso é uma variante da análise (C8), não um Lance do histórico.
    variation: bool,
    /// Modo de estudo (#322): a Linha de estudo em curso, só leitura e fora do log.
    study: Option<StudyLine>,
    /// A `Session` é a de um Exercício do Treino: não é a Partida do usuário e não tem Modo de
    /// estudo.
    exercise: bool,
    /// Peão na última fileira no estudo: a peça é escolhida antes de o Lance entrar na linha.
    study_promotion: Option<(Square, Square)>,
    /// Configuração da Nova Partida (derivada do `GameSetup` ao reabrir).
    config: NewGameConfig,
    notice: Option<(Notice, Instant)>,
    /// Partida online: espelho da sessão do Provedor (só ela escreve).
    online: Option<OnlineBoard>,
    /// Modo espectador (#302): esta Sessão mostra a Partida da Engine online só para ver, e aqui
    /// fica a Sessão do usuário, que volta ao tabuleiro ao sair.
    spectating: Option<Box<Session>>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Self::from_game(Game::new(GameSetup::standard(PolicyKind::Assisted)))
    }

    /// Sessão sobre uma Partida existente (nova, de FEN ou reaberta do log).
    pub fn from_game(game: Game) -> Self {
        // Partida contra a Engine reaberta: o lado da Engine fica pendente e nenhum processo
        // sobe (B25, T5/T11). Só `resume_engine`, após ação e validação do usuário, liga a Engine.
        let pending = game.setup().engine();
        let mut session = Self::with_engine(game, None);
        session.pending_engine = pending;
        session
    }

    fn with_engine(game: Game, engine: Option<GuardedOpponent>) -> Self {
        let mono_offset = game.events().last().map_or(0, |e| e.at.mono_ms);
        let config = NewGameConfig::from_setup(game.setup());
        let online = game.setup().online_game().map(|_| OnlineBoard::default());
        let snapshot = online_overlay(game.snapshot(), None);
        Self {
            snapshot,
            game,
            revision: 0,
            started: Instant::now(),
            interpreter: GestureInterpreter::new(MoveMethod::default()),
            always_queen: false,
            hint: None,
            illegal_at: None,
            engine,
            pending_engine: None,
            engine_locked: None,
            illegal: None,
            illegal_revealed: false,
            mono_offset,
            epoch: 0,
            review: None,
            variation: false,
            study: None,
            exercise: false,
            study_promotion: None,
            online,
            config,
            notice: None,
            spectating: None,
        }
    }

    /// Faz a cena redesenhar quando esta Sessão ocupa o lugar de `previous` no recurso
    /// (Treino troca a Partida por uma de Exercício e depois a devolve): a revisão passa a
    /// ser diferente da última desenhada.
    pub fn supersede(&mut self, previous: &Session) {
        self.revision = previous.revision.wrapping_add(1);
    }

    /// Dá a esta Sessão uma época diferente da de `previous`, que ela encobre sem substituir
    /// (o Exercício do Treino sobre a Partida do usuário, #307). Sem isso, as duas começariam
    /// na época 0 e a troca por outra Partida, `previous.epoch() + 1`, voltaria a coincidir
    /// com a que a persistência acompanha: ela não notaria a troca e gravaria os Eventos da
    /// Partida nova no log da guardada.
    pub fn cover(&mut self, previous: &Session) {
        self.epoch = previous.epoch.wrapping_add(1);
    }

    /// A Partida em si (somente leitura: exportação e persistência).
    pub fn game(&self) -> &Game {
        &self.game
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Revisão em curso, se houver (a posição mostrada: de um Lance da Partida, de uma variante
    /// da Análise ou da Linha de estudo). Durante a revisão a Partida não aceita gestos: fora de
    /// Partida competitiva em andamento, um gesto de mover uma peça inicia o Modo de estudo
    /// (`study_mode`), que também só lê.
    pub fn review(&self) -> Option<&ReviewView> {
        self.review.as_ref()
    }

    /// Entra, navega ou sai (`None`) da revisão. `ply` além do histórico é ignorado.
    pub fn set_review_ply(&mut self, ply: Option<usize>) {
        let next = match ply {
            Some(p) => match self.game.review_at_ply(p) {
                Some(view) => Some(view),
                None => return,
            },
            None => None,
        };
        // Navegar pela Revisão comum deixa o Modo de estudo (a Linha de estudo se perde).
        let leaving_study = self.study.take().is_some();
        self.study_promotion = None;
        if next != self.review || self.variation || leaving_study {
            self.review = next;
            self.variation = false;
            self.interpreter
                .handle(GestureEvent::PanelInteraction, &self.snapshot);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Mostra uma variante da análise no tabuleiro (C8), como numa revisão: somente leitura,
    /// nenhum Comando e nenhum Evento. `view.ply` é o meio-lance de onde a variante parte.
    /// Qualquer navegação da revisão (`set_review_ply`) a substitui.
    pub fn show_variation(&mut self, view: ReviewView) {
        self.study_promotion = None;
        self.review = Some(view);
        self.variation = true;
        self.interpreter
            .handle(GestureEvent::PanelInteraction, &self.snapshot);
        self.revision = self.revision.wrapping_add(1);
    }

    /// A revisão em curso é uma variante da análise?
    pub fn showing_variation(&self) -> bool {
        self.variation && self.review.is_some()
    }

    /// Aviso do último Lance ilegal, enquanto recente.
    /// Nas Políticas competitivas não há aviso nem explicação durante a Partida (DEC-32).
    pub fn illegal_notice(&self) -> Option<IllegalNotice> {
        self.illegal
            .filter(|_| self.illegal_recently() && !self.is_competitive())
    }

    pub fn illegal_revealed(&self) -> bool {
        self.illegal_revealed
    }

    /// "Por quê?": mostra o motivo no modo "após tentativa".
    pub fn reveal_illegal(&mut self) {
        self.illegal_revealed = true;
        self.illegal_at = Some(Instant::now());
    }

    /// Ocorrências ilegais do log, em ordem (a Partida não as conta como Lances).
    /// Nas Políticas competitivas a explicação só vem depois do resultado (§12).
    pub fn illegal_incidents(&self) -> Vec<IllegalIncident> {
        if self.is_competitive() && self.snapshot.outcome.is_none() {
            return Vec::new();
        }
        let mut plies = 0usize;
        let mut out = Vec::new();
        for event in self.game.events() {
            match &event.kind {
                EventKind::MoveCompleted { .. } | EventKind::MoveRedone { .. } => plies += 1,
                EventKind::MoveUndone { .. } => plies = plies.saturating_sub(1),
                EventKind::IllegalMoveRejected {
                    side,
                    from,
                    to,
                    reason,
                } => out.push(IllegalIncident {
                    after_ply: plies,
                    side: *side,
                    notice: IllegalNotice {
                        from: *from,
                        to: *to,
                        reason: *reason,
                    },
                }),
                _ => {}
            }
        }
        out
    }

    /// PGN da Partida (só Lances legais; comentários opcionais, DEC-44). `notes` são as
    /// anotações de estudo `(meio-lance, texto)`, exportadas como comentários.
    pub fn export_pgn(&self, include_comments: bool, notes: &[(usize, String)]) -> String {
        let wall = self.now().wall_ms;
        self.game.to_pgn(&PgnOptions {
            event: "Partida casual".into(),
            site: "Chess Studio".into(),
            date: wall.map(chess_game::pgn_date_from_unix_ms),
            white: "Brancas".into(),
            black: "Pretas".into(),
            include_comments,
            study_notes: notes.to_vec(),
            ..PgnOptions::default()
        })
    }

    /// Carrega uma posição por FEN como nova Partida (mesma Política). FEN inválido
    /// devolve o erro e **não altera nada** (DB-02).
    pub fn load_fen(&mut self, fen: &str) -> Result<(), FenError> {
        let setup = GameSetup::from_fen(self.snapshot.policy, fen.trim())?;
        self.replace_game(Game::new(setup));
        Ok(())
    }

    /// Abre uma Partida **Assistida de estudo** a partir de um FEN (Biblioteca, #49), qualquer
    /// que seja a Política da Partida atual. FEN inválido devolve o erro e não altera nada.
    pub fn study_from_fen(&mut self, fen: &str) -> Result<(), FenError> {
        let setup = GameSetup::from_fen(PolicyKind::Assisted, fen.trim())?;
        self.replace_game(Game::new(setup));
        Ok(())
    }

    /// Substitui a Partida por outra já pronta (reaberta do banco ou convertida de PGN): época
    /// nova, para a persistência e as Anotações acompanharem.
    pub fn open_game(&mut self, game: Game) {
        self.replace_game(game);
    }

    /// Troca a Partida preservando as preferências de entrada.
    fn replace_game(&mut self, game: Game) {
        self.replace_with(Self::from_game(game));
    }

    fn replace_with(&mut self, fresh: Session) {
        let method = self.interpreter.method();
        let always_queen = self.always_queen;
        let epoch = self.epoch.wrapping_add(1);
        let revision = self.revision.wrapping_add(1);
        *self = fresh;
        self.interpreter.set_method(method);
        // Sem dama automática nas Políticas competitivas (DEC-40).
        self.always_queen = always_queen && !self.is_competitive();
        self.epoch = epoch;
        self.revision = revision;
    }

    /// Estado atual da Partida (única fonte para desenhar).
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Muda a cada alteração da Partida; a cena só se reconstrói quando ele muda.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn gesture_visual(&self) -> GestureVisual {
        self.interpreter.visual()
    }

    pub fn move_method(&self) -> MoveMethod {
        self.interpreter.method()
    }

    /// Muda o método de movimento (em memória; a persistência é do chess-store).
    pub fn set_move_method(&mut self, method: MoveMethod) {
        if self.interpreter.method() != method {
            self.interpreter.set_method(method);
        }
    }

    pub fn always_queen(&self) -> bool {
        self.always_queen
    }

    /// Opção "sempre dama" (só no Assistido, DEC-40). Ligada com o seletor aberto,
    /// promove a dama na hora.
    pub fn set_always_queen(&mut self, on: bool) {
        if self.is_competitive() {
            return;
        }
        self.always_queen = on;
        if on && self.promotion_pending().is_some() {
            self.command(Command::ChoosePromotion {
                piece: Piece::Queen,
            });
        }
    }

    pub fn illegal_recently(&self) -> bool {
        self.illegal_at
            .is_some_and(|at| at.elapsed() < ILLEGAL_NOTICE)
    }

    /// Dica de encaixe do último gesto; é consumida por quem anima a cena.
    pub fn take_hint(&mut self) -> Option<SettleHint> {
        self.hint.take()
    }

    fn now(&self) -> Timestamp {
        let mono_ms = u64::try_from(self.started.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(self.mono_offset);
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok());
        Timestamp { mono_ms, wall_ms }
    }

    /// Evento de gesto -> Comandos do intérprete -> Partida. Numa Revisão (fora de Partida
    /// competitiva em andamento) ou em estudo, o gesto joga na Linha de estudo, nunca na Partida.
    pub fn gesture(&mut self, event: GestureEvent) {
        // Na vez da Engine o ponteiro não move nada (ela joga as próprias peças).
        // Modo de estudo (#322): numa Revisão ou na Linha de estudo o gesto joga na linha.
        if let Some(position) = self.study_position() {
            self.study_gesture(event, &position);
            return;
        }
        if self.engine_turn() || self.review.is_some() {
            return;
        }
        if self.online.is_some() {
            self.online_gesture(event);
            return;
        }
        let visual = self.interpreter.visual();
        let commands = self.interpreter.handle(event, &self.snapshot);
        for command in commands {
            let start = match command {
                Command::Release { from, .. } => Some(
                    visual
                        .drag_world
                        .map_or_else(|| lifted(chess_input::square_center(from)), lifted),
                ),
                _ => None,
            };
            let released = matches!(command, Command::Release { .. });
            self.apply(command, start);
            if released {
                self.interpreter
                    .handle(GestureEvent::Resolved, &self.snapshot);
            }
        }
        // Mudanças por fora do gesto (desfazer, promoção) invalidam a seleção.
        self.interpreter
            .handle(GestureEvent::Resync, &self.snapshot);
    }

    /// Comando vindo da interface (painel e seletor de promoção).
    pub fn command(&mut self, command: Command) {
        if self.review.is_some() {
            // Só a escolha da peça de uma promoção no estudo vale numa Revisão (#322).
            self.study_command(&command);
            return;
        }
        if self.online.is_some() {
            self.online_command(&command);
            return;
        }
        self.apply(command, None);
        self.interpreter
            .handle(GestureEvent::Resync, &self.snapshot);
    }

    /// Desfazer. Contra a Engine desfaz também a resposta dela, senão ela jogaria de novo
    /// na hora e o Lance do usuário nunca poderia ser desfeito (DEC-39).
    pub fn undo(&mut self) {
        self.command(Command::Undo);
        if self.engine_turn() && self.snapshot.can_undo {
            self.command(Command::Undo);
        }
    }

    /// Descarta a Partida e começa outra, com a mesma preferência de movimento.
    #[cfg(test)]
    pub fn new_game(&mut self) {
        self.replace_game(Game::new(GameSetup::standard(PolicyKind::Assisted)));
    }

    /// Começa a Partida da tela de Nova Partida entre dois jogadores locais. Passa por
    /// `replace_with` (época nova), então a persistência a grava e a torna retomável, em
    /// qualquer Política. Contra a Engine é [`Session::start_vs_engine`].
    pub fn start(&mut self, config: &NewGameConfig) {
        let mut config = config.clone();
        config.opponent = Opponent::TwoLocal;
        let game = Game::new(config.to_setup());
        let mut fresh = Self::with_engine(game, None);
        fresh.config = config;
        self.replace_with(fresh);
    }

    /// Começa a Partida da tela de Nova Partida contra a Engine em `engine`, que joga o lado
    /// oposto ao do usuário, se a Trava de fair play deixar (FP-01). Recusada, nada muda: a
    /// Partida atual continua no tabuleiro. Com outro adversário em `config`, é
    /// [`Session::start`].
    pub fn start_vs_engine(
        &mut self,
        config: &NewGameConfig,
        engine: EngineConfig,
        fair: &FairPlay,
    ) -> Result<(), FairPlayLocked> {
        let game = Game::new(config.to_setup());
        let seat = game
            .setup()
            .engine()
            .filter(|_| config.opponent == Opponent::Engine);
        let Some(seat) = seat else {
            self.start(config);
            return Ok(());
        };
        let opponent = GuardedOpponent::start(fair, &game, seat, engine)?;
        let mut fresh = Self::with_engine(game, Some(opponent));
        fresh.config = config.clone();
        self.replace_with(fresh);
        Ok(())
    }

    pub fn config(&self) -> &NewGameConfig {
        &self.config
    }

    pub fn user_side(&self) -> Color {
        self.config.user_side
    }

    pub fn is_competitive(&self) -> bool {
        self.snapshot.policy != PolicyKind::Assisted
    }

    /// Partida competitiva ainda sem resultado: dicas, anotações e análise ficam travadas
    /// (UI-08). Com o resultado, a Partida pode ser revisada e analisada. Fonte única da
    /// verdade: delega a `hud_policy` (Política x momento).
    pub fn competitive_in_progress(&self) -> bool {
        crate::hud_policy::allowance(self).restricted()
    }

    /// Aviso da arbitragem ainda visível.
    pub fn notice(&self) -> Option<&Notice> {
        self.notice
            .as_ref()
            .filter(|(_, at)| at.elapsed() < NOTICE_SECS)
            .map(|(n, _)| n)
    }

    /// Relógio agora (tempo restante, quem corre, bandeira); `None` sem controle de tempo.
    pub fn clock_reading(&self) -> Option<ClockReading> {
        self.snapshot.clock_at(self.now())
    }

    /// O usuário pode acionar o relógio de `side` agora? Só nas Políticas competitivas,
    /// com a Partida em curso e fora de Pausa; o relógio é o de quem tem a vez e, contra
    /// a Engine, só na vez do usuário (a Engine aciona o dela via `EngineMove`, DEC-33).
    pub fn can_press_clock(&self, side: Color) -> bool {
        self.online.is_none()
            && self.is_competitive()
            && self.snapshot.outcome.is_none()
            && !self.snapshot.paused
            && self.review.is_none()
            && self.snapshot.side_to_move == side
            && (self.config.opponent == Opponent::TwoLocal || side == self.config.user_side)
    }

    /// Aciona o relógio do lado da vez (botão 3D, widget 2D, painel e Espaço). O gesto em
    /// curso é cancelado antes: a peça não se solta sozinha.
    pub fn press_clock(&mut self) {
        if !self.can_press_clock(self.snapshot.side_to_move) {
            return;
        }
        self.gesture(GestureEvent::Escape);
        self.command(Command::PressClock);
    }

    /// Registra a bandeira caída: um Comando que chega com o tempo esgotado só grava
    /// `FlagFell` e o resultado (o Comando em si é descartado).
    pub fn tick(&mut self) {
        // Online, o tempo e a bandeira são do Provedor (PO-07).
        if self.online.is_none()
            && self.snapshot.outcome.is_none()
            && self.clock_reading().is_some_and(|r| r.flag.is_some())
        {
            self.command(Command::PressClock);
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.online.is_some() {
            return;
        }
        let command = if self.snapshot.paused {
            Command::Resume
        } else {
            Command::Pause
        };
        self.gesture(GestureEvent::Escape);
        self.command(command);
    }

    /// Reclamação de empate pelo lado da vez, com Lance anunciado opcional.
    pub fn claim_draw(&mut self, announced: Option<Move>) {
        self.command(match announced {
            Some(mv) => Command::ClaimDrawWithMove { mv },
            None => Command::ClaimDraw,
        });
    }

    /// Retratar a peça solta (ou a promoção pendente). Lance legal feito não se retrata.
    pub fn retract(&mut self) {
        self.command(Command::RetractMove);
    }

    /// Abandona: o lado da vez (dois jogadores no mesmo computador) ou, contra a Engine,
    /// sempre o lado do usuário.
    pub fn resign_side_to_move(&mut self) {
        if self.online.is_some() {
            // Pedido ao Provedor (a interface confirma antes); a Partida só muda com o retrato.
            self.online_request(OnlineIntent::Resign);
            return;
        }
        let side: Color = match &self.engine {
            Some(engine) => engine.seat().color.opposite(),
            None => self.snapshot.side_to_move,
        };
        self.command(Command::Resign { side });
    }

    // --- Engine adversária (B9) ---------------------------------------------

    /// Começa uma Partida Assistido contra a Engine em `config` (ponto de extensão da
    /// tela de Nova Partida: ela só precisa chamar isto com o lado, o Elo e a Engine), se a
    /// Trava de fair play deixar (FP-01).
    pub fn start_engine_game(
        &mut self,
        seat: EngineSeat,
        config: EngineConfig,
        fair: &FairPlay,
    ) -> Result<(), FairPlayLocked> {
        let new = NewGameConfig {
            user_side: seat.color.opposite(),
            opponent: Opponent::Engine,
            engine_elo: seat.elo,
            ..NewGameConfig::default()
        };
        self.start_vs_engine(&new, config, fair)
    }

    /// A Engine joga neste momento (a interface ignora o ponteiro)?
    pub fn engine_turn(&self) -> bool {
        let seat = self
            .engine
            .as_ref()
            .map(GuardedOpponent::seat)
            .or(self.pending_engine);
        seat.is_some_and(|seat| {
            self.snapshot.outcome.is_none() && self.snapshot.side_to_move == seat.color
        })
    }

    /// Partida contra a Engine reaberta (ou recusada pela Trava de fair play), com a Engine
    /// ainda desligada (aguarda o usuário).
    pub fn engine_pending(&self) -> Option<EngineSeat> {
        self.pending_engine
    }

    /// A última recusa da Trava de fair play à Engine adversária desta Partida (FP-01).
    pub fn engine_locked(&self) -> Option<FairPlayLocked> {
        self.engine_locked
    }

    /// Liga a Engine de uma Partida reaberta, com um executável já liberado pelo usuário, se a
    /// Trava de fair play deixar (FP-01). Sem Engine pendente não faz nada.
    pub fn resume_engine(
        &mut self,
        config: EngineConfig,
        fair: &FairPlay,
    ) -> Result<(), FairPlayLocked> {
        let Some(seat) = self.pending_engine else {
            return Ok(());
        };
        match GuardedOpponent::start(fair, &self.game, seat, config) {
            Ok(engine) => {
                self.pending_engine = None;
                self.engine = Some(engine);
                self.engine_locked = None;
                Ok(())
            }
            Err(locked) => {
                self.engine_locked = Some(locked);
                Err(locked)
            }
        }
    }

    /// Há Engine adversária nesta Partida?
    pub fn engine_active(&self) -> bool {
        self.engine.is_some()
    }

    pub fn engine(&self) -> Option<&EnginePlayer> {
        self.engine.as_ref().map(GuardedOpponent::player)
    }

    /// Atraso de resposta da Engine adversária (#335, Opções > Engines): ela segura o Lance
    /// até esse tempo, só para parecer que pensa. Sem Engine na Partida, não faz nada.
    pub fn set_engine_think_delay(&mut self, delay: std::time::Duration) {
        if let Some(engine) = &mut self.engine {
            engine.set_think_delay(delay);
        }
    }

    pub fn engine_retry(&mut self) {
        if let Some(engine) = &mut self.engine {
            engine.retry();
        }
    }

    pub fn engine_replace(&mut self, config: EngineConfig) {
        if let Some(engine) = &mut self.engine {
            engine.replace_engine(config);
        }
    }

    /// Chamado a cada quadro: não bloqueia (a Engine vive em thread própria). A Engine só
    /// joga com a licença da Trava de fair play (FP-01); recusada, ela sai (o processo termina
    /// e a resposta pendente nunca entra) e o lado dela fica pendente, como numa Partida
    /// reaberta, até a Trava deixar e o usuário a religar.
    pub fn tick_engine(&mut self, fair: &FairPlay) {
        let at = self.now();
        let Some(engine) = &mut self.engine else {
            return;
        };
        match engine.drive(fair, &mut self.game, at) {
            Ok(true) => self.game_advanced_by_engine(),
            Ok(false) => {}
            Err(locked) => {
                let seat = engine.seat();
                self.engine = None;
                self.pending_engine = Some(seat);
                self.engine_locked = Some(locked);
            }
        }
    }

    /// A Engine adversária jogou: a Partida andou. Um estudo em curso continua onde está (#322):
    /// só a Partida e o aviso [`Session::study_game_advanced`] mudam.
    fn game_advanced_by_engine(&mut self) {
        self.snapshot = self.game.snapshot();
        self.revision = self.revision.wrapping_add(1);
        self.resync_interpreter();
    }

    fn apply(&mut self, command: Command, start: Option<Vec3>) {
        // A Partida online só é escrita pela sessão do Provedor (ADR-0007).
        if self.online.is_some() {
            return;
        }
        match self.game.handle(command.clone(), self.now()) {
            Ok(events) => {
                if events.is_empty() {
                    return;
                }
                if let (Command::Release { from, to }, Some(start)) = (&command, start) {
                    self.note_release(*from, *to, start, &events);
                }
                self.note_arbitration(&events);
                self.snapshot = self.game.snapshot();
                self.revision = self.revision.wrapping_add(1);
            }
            Err(rejection) => self.note_rejection(&command, start, &rejection),
        }
    }

    /// Comando recusado pela Partida: a peça arrastada volta à origem e o usuário é avisado
    /// quando a arbitragem avisaria (obrigação de peça tocada, retratação, reclamação).
    fn note_rejection(&mut self, command: &Command, start: Option<Vec3>, rejection: &Rejection) {
        let notice = match (rejection, command) {
            (Rejection::TouchedPieceObligation { must_move_from }, _) => {
                Some(Notice::TouchObligation(must_move_from.clone()))
            }
            (Rejection::MoveAlreadyMade, Command::RetractMove) => Some(Notice::CannotRetract),
            (Rejection::DrawClaimRightLost, _) => Some(Notice::ClaimRightLost),
            (Rejection::ClaimedMoveIllegal, _) => Some(Notice::ClaimedMoveIllegal),
            _ => None,
        };
        match notice {
            Some(notice) => self.notice = Some((notice, Instant::now())),
            None => warn!("Comando {:?} recusado: {rejection}", command.kind()),
        }
        if let (Command::Release { from, .. }, Some(start)) = (command, start) {
            self.hint = Some(SettleHint {
                square: *from,
                from: start,
            });
            // A cena só se reconstrói quando a revisão muda: a peça precisa voltar.
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Avisos da arbitragem competitiva, a partir dos Eventos.
    fn note_arbitration(&mut self, events: &[chess_game::Event]) {
        let ended = events
            .iter()
            .any(|e| matches!(e.kind, EventKind::GameEnded { .. }));
        for event in events {
            let notice = match &event.kind {
                EventKind::InfractionRecorded { count, .. } => Some(Notice::Infraction {
                    count: *count,
                    ended,
                }),
                EventKind::DrawClaimAccepted { .. } => Some(Notice::ClaimAccepted),
                EventKind::DrawClaimRejected { .. } => Some(Notice::ClaimRejected),
                _ => None,
            };
            if let Some(notice) = notice {
                self.notice = Some((notice, Instant::now()));
            }
        }
    }

    fn note_release(
        &mut self,
        from: Square,
        to: Square,
        start: Vec3,
        events: &[chess_game::Event],
    ) {
        let has = |f: fn(&EventKind) -> bool| events.iter().any(|e| f(&e.kind));
        if has(|k| matches!(k, EventKind::IllegalMoveRejected { .. })) {
            // Lance ilegal no Assistido: a peça volta para a origem (DEC-34).
            self.hint = Some(SettleHint {
                square: from,
                from: start,
            });
            self.illegal_at = Some(Instant::now());
            self.illegal_revealed = false;
            self.illegal = events.iter().find_map(|e| match &e.kind {
                EventKind::IllegalMoveRejected {
                    from, to, reason, ..
                } => Some(IllegalNotice {
                    from: *from,
                    to: *to,
                    reason: *reason,
                }),
                _ => None,
            });
        } else if has(|k| {
            matches!(
                k,
                EventKind::IllegalMoveReleased { .. } | EventKind::MoveMade { .. }
            )
        }) {
            // Simulação FIDE: a peça fica onde foi solta (DEC-32) ou no Lance feito (art. 4.7).
            self.hint = Some(SettleHint {
                square: to,
                from: start,
            });
        } else if has(|k| matches!(k, EventKind::PromotionPending { .. })) {
            self.hint = Some(SettleHint {
                square: to,
                from: start,
            });
            if self.always_queen && self.snapshot.policy == PolicyKind::Assisted {
                self.apply(
                    Command::ChoosePromotion {
                        piece: Piece::Queen,
                    },
                    None,
                );
            }
        } else if has(|k| matches!(k, EventKind::MoveCompleted { .. })) {
            self.hint = Some(SettleHint {
                square: to,
                from: start,
            });
        }
    }
}

fn lifted(p: Vec3) -> Vec3 {
    Vec3::new(p.x, DRAG_HEIGHT, p.z)
}

/// Peças de uma posição, em ordem de casa: casa, cor e tipo.
type PieceList = Vec<(Square, Color, Piece)>;

/// As peças de `position` com a de `from` em `to` (o peão que chegou à casa de promoção, ainda
/// sem a peça escolhida), em ordem de casa, e a cor dela. `None` se `from` está vazia.
fn moved_pieces(
    position: &chess_core::CanonicalPosition,
    from: Square,
    to: Square,
) -> Option<(Color, PieceList)> {
    let (color, piece) = position.piece_at(from)?;
    let mut pieces: Vec<(Square, Color, Piece)> = chess_input::all_squares()
        .filter(|s| *s != from && *s != to)
        .filter_map(|s| position.piece_at(s).map(|(c, p)| (s, c, p)))
        .collect();
    pieces.push((to, color, piece));
    pieces.sort_by_key(|(s, _, _)| (s.rank(), s.file()));
    Some((color, pieces))
}

/// A leitura da Partida online para o tabuleiro: a intenção enviada aparece como o Lance
/// feito (a peça no destino, ainda fora da Posição canônica) e a promoção em escolha, como a
/// Posição visual provisória. Nada disso está no log.
fn online_overlay(mut snapshot: Snapshot, promotion: Option<(Square, Square)>) -> Snapshot {
    let Some(online) = &snapshot.online else {
        return snapshot;
    };
    if let Some(sent) = &online.sent_move {
        snapshot.made_move = Some(MadeMove {
            side: sent.side,
            mv: sent.mv,
            san: sent.san.clone(),
            position_after: sent.position_after.clone(),
        });
    }
    if let Some((from, to)) = promotion
        && let Some((color, pieces)) = moved_pieces(&snapshot.position, from, to)
    {
        snapshot.provisional = Some(ProvisionalView {
            pending_promotion: PendingPromotion {
                side: color,
                from,
                to,
            },
            pieces,
        });
    }
    snapshot
}

/// Partida online (ADR-0007): espelho e intenções.
impl Session {
    /// A Partida no tabuleiro é uma Partida online.
    pub fn is_online(&self) -> bool {
        self.online.is_some()
    }

    /// Id da Partida no Provedor, se a do tabuleiro é online.
    pub fn online_remote_id(&self) -> Option<&str> {
        self.game
            .setup()
            .online_game()
            .map(|o| o.remote_id.as_str())
    }

    /// A Partida online do tabuleiro no banco.
    pub fn online_store_id(&self) -> Option<chess_store::GameId> {
        self.online.as_ref().and_then(|o| o.store_id)
    }

    /// Diz em que linha do banco está a Partida online do tabuleiro (reaberta do banco).
    pub fn set_online_store_id(&mut self, id: Option<chess_store::GameId>) {
        if let Some(board) = &mut self.online {
            board.store_id = id;
        }
    }

    /// A sessão do Provedor da Partida do tabuleiro abriu ou fechou.
    pub fn set_online_live(&mut self, live: bool) {
        let live = live && self.spectating.is_none();
        if let Some(board) = &mut self.online
            && board.live != live
        {
            board.live = live;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Põe uma Partida online no tabuleiro (época nova: a persistência a acompanha).
    pub fn show_online(&mut self, game: Game, store_id: Option<chess_store::GameId>, live: bool) {
        self.replace_game(game);
        if let Some(online) = &mut self.online {
            online.store_id = store_id;
            online.live = live;
        }
    }

    /// Acompanha a Partida online que a sessão do Provedor escreveu. Só copia: a Partida do
    /// tabuleiro nunca é escrita aqui. Outra Partida (outro id) é ignorada.
    pub fn mirror_online(&mut self, game: &Game, live: bool) {
        // A mesma Partida: o mesmo Provedor e o mesmo id (o FICS e o Lichess numeram cada um a
        // sua maneira).
        let same = match (game.setup().online_game(), self.game.setup().online_game()) {
            (Some(theirs), Some(ours)) => {
                theirs.provider == ours.provider && theirs.remote_id == ours.remote_id
            }
            _ => false,
        };
        if !same {
            return;
        }
        // O modo espectador nunca fica ao vivo: os gestos não viram intenção.
        let live = live && self.spectating.is_none();
        let Some(board) = &mut self.online else {
            return;
        };
        let was_live = board.live;
        board.live = live;
        let grew = game.events().len() != self.game.events().len();
        let changed = grew
            || game.sent_move() != self.game.sent_move()
            || game.snapshot().online != self.game.snapshot().online;
        if !changed {
            if was_live != live {
                self.revision = self.revision.wrapping_add(1);
            }
            return;
        }
        if grew {
            // O relógio do Provedor conta a partir do último retrato (PO-07).
            self.mono_offset = game.events().last().map_or(0, |e| e.at.mono_ms);
            self.started = Instant::now();
        }
        self.game = game.clone();
        // Saiu da vez (ou acabou): a promoção em escolha deixa de valer.
        if (self.game.sent_move().is_some() || self.game.snapshot().is_over())
            && let Some(board) = &mut self.online
        {
            board.promotion = None;
        }
        self.refresh_online();
        self.interpreter
            .handle(GestureEvent::Resync, &self.snapshot);
    }

    fn refresh_online(&mut self) {
        let promotion = self.online.as_ref().and_then(|o| o.promotion);
        self.snapshot = online_overlay(self.game.snapshot(), promotion);
        self.revision = self.revision.wrapping_add(1);
    }

    /// O jogador local pode mover agora? Sessão aberta, na vez dele, sem intenção à espera,
    /// sem dessincronização, sem fim e fora da revisão.
    pub fn online_can_move(&self) -> bool {
        let Some(board) = &self.online else {
            return false;
        };
        let Some(info) = self.game.setup().online_game() else {
            return false;
        };
        let snapshot = self.game.snapshot();
        let view = snapshot.online.as_ref();
        board.live
            && board.promotion.is_none()
            && self.review.is_none()
            && !snapshot.is_over()
            && snapshot.side_to_move == info.local_color
            && view.is_none_or(|v| v.sent_move.is_none() && v.desync.is_none())
    }

    /// Pedido ao Provedor (abandonar, empate, abortar, reclamar vitória).
    pub fn online_request(&mut self, intent: OnlineIntent) {
        // Modo espectador: a Partida é da Engine online; nada do tabuleiro vira pedido.
        if self.spectating.is_some() {
            return;
        }
        if let Some(board) = &mut self.online {
            board.intents.push(intent);
        }
    }

    /// As intenções desde a última consulta, na ordem (o serviço online as envia).
    pub fn take_online_intents(&mut self) -> Vec<OnlineIntent> {
        self.online
            .as_mut()
            .map(|o| std::mem::take(&mut o.intents))
            .unwrap_or_default()
    }

    fn online_gesture(&mut self, event: GestureEvent) {
        if !self.online_can_move() {
            // Fora da vez o ponteiro não move nada; um arrasto em curso volta à origem.
            self.interpreter
                .handle(GestureEvent::Escape, &self.snapshot);
            return;
        }
        let visual = self.interpreter.visual();
        let commands = self.interpreter.handle(event, &self.snapshot);
        for command in commands {
            let Command::Release { from, to } = command else {
                continue;
            };
            let start = visual
                .drag_world
                .map_or_else(|| lifted(chess_input::square_center(from)), lifted);
            self.online_release(from, to, start);
            self.interpreter
                .handle(GestureEvent::Resolved, &self.snapshot);
        }
        self.interpreter
            .handle(GestureEvent::Resync, &self.snapshot);
    }

    /// Peça solta numa Partida online: Lance legal vira intenção; promoção abre a escolha;
    /// ilegal volta à origem (nada sai para o Provedor).
    fn online_release(&mut self, from: Square, to: Square, start: Vec3) {
        let position = &self.snapshot.position;
        let promotes = matches!(position.piece_at(from), Some((_, Piece::Pawn)))
            && (to.rank() == 7 || to.rank() == 0);
        let legal = position
            .legal_moves()
            .into_iter()
            .any(|m| m.from() == from && m.to() == to);
        if !legal {
            self.hint = Some(SettleHint {
                square: from,
                from: start,
            });
            self.revision = self.revision.wrapping_add(1);
            return;
        }
        self.hint = Some(SettleHint {
            square: to,
            from: start,
        });
        if promotes {
            if let Some(board) = &mut self.online {
                board.promotion = Some((from, to));
            }
            self.refresh_online();
            return;
        }
        self.online_request(OnlineIntent::Play(Move::new(from, to, None)));
        self.revision = self.revision.wrapping_add(1);
    }

    fn online_command(&mut self, command: &Command) {
        let promotion = self.online.as_ref().and_then(|o| o.promotion);
        match (command, promotion) {
            (Command::ChoosePromotion { piece }, Some((from, to))) => {
                if let Some(board) = &mut self.online {
                    board.promotion = None;
                }
                self.online_request(OnlineIntent::Play(Move::new(from, to, Some(*piece))));
                self.refresh_online();
            }
            (Command::RetractMove, Some((from, _))) => {
                if let Some(board) = &mut self.online {
                    board.promotion = None;
                }
                self.hint = Some(SettleHint {
                    square: from,
                    from: lifted(chess_input::square_center(from)),
                });
                self.refresh_online();
            }
            (Command::OfferDraw { .. }, _) => self.online_request(OnlineIntent::OfferDraw),
            (Command::AcceptDraw, _) => self.online_request(OnlineIntent::AcceptDraw),
            (Command::DeclineDraw, _) => self.online_request(OnlineIntent::DeclineDraw),
            (Command::Resign { .. }, _) => self.online_request(OnlineIntent::Resign),
            // Desfazer, relógio, Pausa, toque e reclamações locais não existem online (CX-19).
            _ => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chess_game::{EndReason, GameResult};

    /// Sem trava ligada (nenhuma Partida online contra pessoa em andamento).
    fn unlocked() -> FairPlay {
        FairPlay::new(chess_net::FairPlayGuard::new())
    }
    use chess_input::{Modifiers, PointerButton};

    fn sq(name: &str) -> Square {
        name.parse().unwrap()
    }

    fn down(at: &str) -> GestureEvent {
        GestureEvent::PointerDown {
            button: PointerButton::Primary,
            square: Some(sq(at)),
            modifiers: Modifiers::default(),
        }
    }

    fn mv(at: &str) -> GestureEvent {
        GestureEvent::PointerMove {
            square: Some(sq(at)),
            world: chess_input::square_center(sq(at)),
        }
    }

    fn up(at: &str) -> GestureEvent {
        GestureEvent::PointerUp {
            square: Some(sq(at)),
        }
    }

    fn feed(session: &mut Session, events: &[GestureEvent]) {
        for e in events {
            session.gesture(*e);
        }
    }

    fn tap(s: &mut Session, from: &str, to: &str) {
        feed(s, &[down(from), up(from), down(to), up(to)]);
    }

    fn drag(s: &mut Session, from: &str, to: &str) {
        feed(s, &[down(from), mv(from), mv(to), up(to)]);
    }

    fn online_session(moves: &[&str]) -> Session {
        use chess_game::{OnlineGame, OnlinePlayer, ProviderSnapshot, Variant};
        let setup = GameSetup::online(
            OnlineGame {
                provider: "lichess".into(),
                remote_id: "abcd1234".into(),
                local_color: Color::White,
                opponent: chess_game::Opponent::Human,
                white: OnlinePlayer {
                    name: "Ana".into(),
                    rating: None,
                },
                black: OnlinePlayer {
                    name: "Bia".into(),
                    rating: None,
                },
                rated: false,
                days_per_move: Some(3),
            },
            Variant::Standard,
            None,
        )
        .unwrap();
        let mut game = Game::new(setup);
        game.handle(
            Command::Provider(ProviderSnapshot {
                moves: moves.iter().map(|m| (*m).to_owned()).collect(),
                clock: None,
                draw_offer: None,
                end: None,
            }),
            Timestamp::mono(1),
        )
        .unwrap();
        let mut session = Session::new();
        session.show_online(game, None, true);
        session
    }

    #[test]
    fn online_gestures_become_intents_and_never_write_the_game() {
        let mut s = online_session(&[]);
        let events = s.game().events().len();
        tap(&mut s, "e2", "e4");
        assert_eq!(
            s.take_online_intents(),
            vec![OnlineIntent::Play(Move::new(sq("e2"), sq("e4"), None))]
        );
        assert_eq!(s.game().events().len(), events, "só o Provedor escreve");
        // Lance ilegal: nada sai.
        tap(&mut s, "e2", "e5");
        assert!(s.take_online_intents().is_empty());
        // Desfazer, relógio e Pausa não existem online.
        s.undo();
        s.toggle_pause();
        s.press_clock();
        assert_eq!(s.game().events().len(), events);
        assert!(!s.can_press_clock(Color::White));
    }

    #[test]
    fn online_board_is_closed_out_of_turn_and_without_a_live_session() {
        let mut s = online_session(&["e2e4"]);
        assert!(!s.online_can_move(), "vez do adversário");
        tap(&mut s, "e7", "e5");
        assert!(s.take_online_intents().is_empty());
        let mut s = online_session(&[]);
        s.set_online_live(false);
        tap(&mut s, "e2", "e4");
        assert!(
            s.take_online_intents().is_empty(),
            "sem sessão, o tabuleiro não joga"
        );
    }

    #[test]
    fn online_promotion_is_chosen_before_sending() {
        let moves = [
            "a2a4", "h7h6", "a4a5", "h6h5", "a5a6", "h5h4", "a6b7", "h4h3",
        ];
        let mut s = online_session(&moves);
        tap(&mut s, "b7", "a8");
        assert!(s.snapshot().provisional.is_some(), "a escolha da peça abre");
        assert!(s.take_online_intents().is_empty());
        s.command(Command::ChoosePromotion {
            piece: Piece::Knight,
        });
        assert_eq!(
            s.take_online_intents(),
            vec![OnlineIntent::Play(Move::new(
                sq("b7"),
                sq("a8"),
                Some(Piece::Knight)
            ))]
        );
        assert!(s.snapshot().provisional.is_none());
    }

    #[test]
    fn the_sent_move_shows_on_the_board_until_the_provider_answers() {
        let mut s = online_session(&[]);
        let mut game = s.game().clone();
        game.send_move(Move::new(sq("e2"), sq("e4"), None)).unwrap();
        s.mirror_online(&game, true);
        let made = s.snapshot().made_move.clone().unwrap();
        assert_eq!(made.san, "e4");
        assert!(s.snapshot().history.is_empty(), "fora do histórico");
        assert!(!s.online_can_move(), "nenhum segundo envio");
        game.drop_sent_move();
        s.mirror_online(&game, true);
        assert!(s.snapshot().made_move.is_none(), "recusado: a peça volta");
        assert!(s.online_can_move());
    }

    /// Mate do pastor, alternando dois toques e arrasto.
    #[test]
    fn scholars_mate_is_playable_by_gestures() {
        let mut s = Session::new();
        tap(&mut s, "e2", "e4");
        drag(&mut s, "e7", "e5");
        tap(&mut s, "f1", "c4");
        drag(&mut s, "b8", "c6");
        tap(&mut s, "d1", "h5");
        drag(&mut s, "g8", "f6");
        assert!(s.snapshot().outcome.is_none());
        tap(&mut s, "h5", "f7");
        let snap = s.snapshot();
        let sans: Vec<&str> = snap.history.iter().map(|h| h.san.as_str()).collect();
        assert_eq!(sans, ["e4", "e5", "Bc4", "Nc6", "Qh5", "Nf6", "Qxf7#"]);
        let outcome = snap.outcome.unwrap();
        assert_eq!(outcome.result, GameResult::WhiteWins);
        assert_eq!(outcome.reason, EndReason::Checkmate);
    }

    #[test]
    fn illegal_drop_returns_to_origin_and_leaves_the_game_unchanged() {
        let mut s = Session::new();
        let before = s.snapshot().clone();
        drag(&mut s, "e2", "e5");
        assert_eq!(s.snapshot().position, before.position);
        assert!(s.snapshot().history.is_empty());
        let hint = s.take_hint().unwrap();
        assert_eq!(hint.square, sq("e2"), "volta à origem");
        assert!(s.illegal_recently());
        // O destino ilegal não virou outro Lance (e2-e5 nunca vira e2-e4).
        assert_eq!(s.snapshot().side_to_move, Color::White);
    }

    #[test]
    fn legal_drop_hint_targets_the_canonical_destination() {
        let mut s = Session::new();
        let cursor = chess_input::square_center(sq("e4")) + Vec3::new(0.3, 0.0, 0.3);
        feed(
            &mut s,
            &[
                down("e2"),
                GestureEvent::PointerMove {
                    square: Some(sq("e4")),
                    world: cursor,
                },
                up("e4"),
            ],
        );
        let hint = s.take_hint().unwrap();
        assert_eq!(hint.square, sq("e4"));
        assert_eq!((hint.from.x, hint.from.z), (cursor.x, cursor.z));
        assert!(hint.from.y > 0.0, "parte da peça levantada");
    }

    #[test]
    fn dragging_does_not_touch_the_game_until_release() {
        let mut s = Session::new();
        let rev = s.revision();
        feed(&mut s, &[down("e2"), mv("e3"), mv("e4")]);
        assert_eq!(s.revision(), rev);
        assert!(s.snapshot().history.is_empty());
        assert!(s.gesture_visual().lifted);
        s.gesture(GestureEvent::FocusLost);
        s.gesture(up("e4"));
        assert_eq!(s.revision(), rev, "cancelado: nenhum Lance fantasma");
        assert!(!s.gesture_visual().lifted);
    }

    const PROMOTION_FEN: &str = "1r2k3/P7/8/8/8/8/8/4K3 w - - 0 1";

    fn promotion_session() -> Session {
        let mut s = Session::new();
        s.game = Game::new(GameSetup::from_fen(PolicyKind::Assisted, PROMOTION_FEN).unwrap());
        s.snapshot = s.game.snapshot();
        s
    }

    #[test]
    fn promotion_with_capture_asks_for_the_piece_and_esc_cancels() {
        let mut s = promotion_session();
        tap(&mut s, "a7", "b8");
        assert!(s.snapshot().provisional.is_some());
        s.gesture(GestureEvent::Escape);
        assert!(s.snapshot().provisional.is_none());
        assert!(s.snapshot().history.is_empty());
        tap(&mut s, "a7", "b8");
        s.command(Command::ChoosePromotion {
            piece: Piece::Knight,
        });
        assert_eq!(s.snapshot().history[0].san, "axb8=N");
    }

    #[test]
    fn always_queen_promotes_without_the_selector() {
        let mut s = promotion_session();
        s.set_always_queen(true);
        drag(&mut s, "a7", "a8");
        assert!(s.snapshot().provisional.is_none());
        assert_eq!(s.snapshot().history[0].san, "a8=Q");
    }

    #[test]
    fn enabling_always_queen_with_selector_open_promotes_now() {
        let mut s = promotion_session();
        tap(&mut s, "a7", "a8");
        assert!(s.snapshot().provisional.is_some());
        s.set_always_queen(true);
        assert_eq!(s.snapshot().history.len(), 1);
    }

    #[test]
    fn undo_redo_and_new_game_work_through_commands() {
        let mut s = Session::new();
        tap(&mut s, "e2", "e4");
        s.command(Command::Undo);
        assert!(s.snapshot().history.is_empty());
        s.command(Command::Redo);
        assert_eq!(s.snapshot().history.len(), 1);
        s.resign_side_to_move();
        assert_eq!(
            s.snapshot().outcome.unwrap().result,
            GameResult::WhiteWins // as pretas jogam e abandonam
        );
        s.new_game();
        assert!(s.snapshot().history.is_empty());
        assert!(s.snapshot().outcome.is_none());
    }

    #[test]
    fn engine_turn_ignores_the_pointer_and_resign_is_the_users() {
        let mut s = Session::new();
        s.start_engine_game(
            EngineSeat {
                color: Color::Black,
                elo: 1500,
            },
            EngineConfig::new("/nao/existe/engine"),
            &unlocked(),
        )
        .unwrap();
        assert!(s.engine_active());
        tap(&mut s, "e2", "e4");
        assert!(s.engine_turn());
        // Na vez da Engine, mexer nas peças pretas não vale.
        drag(&mut s, "e7", "e5");
        assert_eq!(s.snapshot().history.len(), 1);
        s.resign_side_to_move();
        let outcome = s.snapshot().outcome.unwrap();
        assert_eq!(outcome.result, GameResult::BlackWins);
        assert_eq!(outcome.reason, EndReason::Resignation);
        // "Nova Partida" volta a dois jogadores.
        s.new_game();
        assert!(!s.engine_active());
    }

    #[test]
    fn reopened_engine_game_has_no_process_until_the_user_resumes() {
        let seat = EngineSeat {
            color: Color::Black,
            elo: 1500,
        };
        let setup = GameSetup::standard(PolicyKind::Assisted).with_engine(seat);
        let mut s = Session::from_game(Game::new(setup));
        // B25: reabrir não executa nada; a Engine fica pendente e segura a vez dela.
        assert!(!s.engine_active());
        assert_eq!(s.engine_pending(), Some(seat));
        tap(&mut s, "e2", "e4");
        assert!(s.engine_turn(), "o usuário não joga pelas pretas");
        drag(&mut s, "e7", "e5");
        assert_eq!(s.snapshot().history.len(), 1);
        // Ação explícita (já com caminho liberado): agora sim a Engine existe.
        s.resume_engine(EngineConfig::new("/nao/existe/engine"), &unlocked())
            .unwrap();
        assert!(s.engine_active());
        assert_eq!(s.engine_pending(), None);
    }

    #[test]
    fn resume_without_pending_engine_is_a_no_op() {
        let mut s = Session::new();
        s.resume_engine(EngineConfig::new("/nao/existe/engine"), &unlocked())
            .unwrap();
        assert!(!s.engine_active());
    }

    #[test]
    fn review_is_read_only_and_does_not_create_events() {
        let mut s = Session::new();
        tap(&mut s, "e2", "e4");
        drag(&mut s, "e7", "e5");
        let events_before = s.game().events().len();
        let snapshot = s.snapshot().clone();
        s.set_review_ply(Some(1));
        assert_eq!(s.review().unwrap().ply, 1);
        assert_eq!(s.review().unwrap().last_move.as_ref().unwrap().san, "e4");
        // Gestos e Comandos são ignorados enquanto revisa.
        tap(&mut s, "g1", "f3");
        s.command(Command::Undo);
        assert_eq!(s.game().events().len(), events_before);
        assert_eq!(s.snapshot(), &snapshot);
        s.set_review_ply(Some(99));
        assert_eq!(s.review().unwrap().ply, 1, "ply inválido é ignorado");
        s.set_review_ply(None);
        assert!(s.review().is_none());
        tap(&mut s, "g1", "f3");
        assert_eq!(s.snapshot().history.len(), 3);
    }

    #[test]
    fn review_works_on_a_finished_game_without_changing_the_result() {
        let mut s = Session::new();
        tap(&mut s, "e2", "e4");
        s.command(Command::Resign { side: Color::Black });
        let outcome = s.snapshot().outcome;
        s.set_review_ply(Some(0));
        assert!(s.review().unwrap().is_start);
        assert_eq!(s.snapshot().outcome, outcome);
    }

    #[test]
    fn illegal_drop_is_recorded_with_its_reason_outside_the_legal_history() {
        let mut s = Session::new();
        tap(&mut s, "e2", "e4");
        drag(&mut s, "e7", "e2"); // e7 -> e2 não é Lance de peão
        let notice = s.illegal_notice().unwrap();
        assert_eq!(notice.from, sq("e7"));
        let incidents = s.illegal_incidents();
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].after_ply, 1);
        assert_eq!(s.snapshot().history.len(), 1);
        assert!(
            !s.export_pgn(true, &[]).contains("e2"),
            "ilegal fora do PGN"
        );
    }

    fn competitive(policy: PolicyKind) -> Session {
        let mut s = Session::new();
        s.start(&NewGameConfig::for_policy(policy));
        s
    }

    #[test]
    fn fide_illegal_drop_stays_where_it_was_dropped_until_the_clock() {
        let mut s = competitive(PolicyKind::FideSimulation);
        drag(&mut s, "e2", "e5");
        let snap = s.snapshot();
        let release = snap.provisional_release.as_ref().unwrap();
        assert_eq!((release.from, release.to), (sq("e2"), sq("e5")));
        assert_eq!(
            s.take_hint().unwrap().square,
            sq("e5"),
            "fica onde foi solta"
        );
        assert!(!s.illegal_recently(), "sem aviso de Lance ilegal (DEC-32)");
        // Espaço / botão: a Infração é concluída e a posição regular volta.
        s.press_clock();
        let snap = s.snapshot();
        assert!(snap.provisional_release.is_none());
        assert_eq!(snap.infractions_white, 1);
        assert!(matches!(
            s.notice(),
            Some(Notice::Infraction {
                count: 1,
                ended: false
            })
        ));
    }

    #[test]
    fn fide_retract_fixes_an_illegal_drop_but_not_a_legal_one() {
        let mut s = competitive(PolicyKind::FideSimulation);
        drag(&mut s, "e2", "e5");
        s.retract();
        assert!(s.snapshot().provisional_release.is_none());
        assert_eq!(
            s.snapshot().must_move_from,
            vec![sq("e2")],
            "obrigação mantida"
        );
        drag(&mut s, "e2", "e4");
        s.retract();
        assert!(
            s.snapshot().made_move.is_some(),
            "Lance legal não volta (art. 4.7)"
        );
        assert_eq!(s.notice(), Some(&Notice::CannotRetract));
        s.press_clock();
        assert_eq!(s.snapshot().history[0].san, "e4");
        assert_eq!(s.snapshot().side_to_move, Color::Black);
    }

    #[test]
    fn touch_obligation_rejects_the_drop_of_another_piece_and_the_piece_returns() {
        let mut s = competitive(PolicyKind::FideSimulation);
        feed(&mut s, &[down("e2"), up("e2")]);
        feed(&mut s, &[GestureEvent::Escape]);
        let rev = s.revision();
        drag(&mut s, "d2", "d4");
        assert!(s.snapshot().made_move.is_none());
        assert!(matches!(s.notice(), Some(Notice::TouchObligation(sqs)) if sqs == &[sq("e2")]));
        assert_eq!(s.take_hint().unwrap().square, sq("d2"), "volta à origem");
        assert_ne!(s.revision(), rev, "a cena é reanimada");
    }

    #[test]
    fn the_clock_is_pressed_by_the_side_to_move_only_and_never_by_itself() {
        let mut s = competitive(PolicyKind::FideSimulation);
        assert!(s.can_press_clock(Color::White));
        assert!(
            !s.can_press_clock(Color::Black),
            "o relógio é de quem tem a vez"
        );
        s.tick();
        assert!(s.snapshot().history.is_empty(), "nada acontece sozinho");
        drag(&mut s, "e2", "e4");
        s.press_clock();
        assert!(!s.can_press_clock(Color::White));
        assert!(s.can_press_clock(Color::Black));
        // No Assistido o relógio não é acionado pelo usuário.
        assert!(!Session::new().can_press_clock(Color::White));
    }

    #[test]
    fn pause_blocks_the_clock_and_resume_restores_it() {
        let mut s = competitive(PolicyKind::FideSimulation);
        s.toggle_pause();
        assert!(s.snapshot().paused && !s.can_press_clock(Color::White));
        s.toggle_pause();
        assert!(!s.snapshot().paused && s.can_press_clock(Color::White));
    }

    #[test]
    fn claim_without_a_basis_is_rejected_with_the_penalty() {
        let mut s = competitive(PolicyKind::FideSimulation);
        s.claim_draw(None);
        assert_eq!(s.notice(), Some(&Notice::ClaimRejected));
        assert!(s.snapshot().outcome.is_none());
        let mv: Move = "e2e4".parse().unwrap();
        s.claim_draw(Some(mv));
        assert!(s.snapshot().outcome.is_none());
    }

    #[test]
    fn a_new_game_starts_with_the_configuration_and_competitive_has_no_auto_queen() {
        let mut s = Session::new();
        s.set_always_queen(true);
        s.start(&NewGameConfig::for_policy(PolicyKind::FideSimulation));
        assert_eq!(s.snapshot().policy, PolicyKind::FideSimulation);
        assert!(!s.always_queen(), "sem dama automática nas competitivas");
        s.set_always_queen(true);
        assert!(!s.always_queen());
        assert!(s.snapshot().clock.is_some(), "controle clássico padrão");
    }

    #[test]
    fn same_policy_through_the_same_commands_regardless_of_presentation() {
        // AC-02: a Partida só conhece Comandos; 2D e 3D enviam os mesmos.
        let mut a = competitive(PolicyKind::FideSimulation);
        let mut b = competitive(PolicyKind::FideSimulation);
        drag(&mut a, "g1", "f3");
        a.press_clock();
        b.command(Command::Touch { square: sq("g1") });
        b.command(Command::Release {
            from: sq("g1"),
            to: sq("f3"),
        });
        b.command(Command::PressClock);
        assert_eq!(a.snapshot().position, b.snapshot().position);
        assert_eq!(a.snapshot().history, b.snapshot().history);
    }

    // --- Modo de estudo e Linha de estudo (#322) ---------------------------------------

    /// Partida Assistida com `moves` (ex.: "e2e4") jogados por gestos.
    fn played(moves: &[&str]) -> Session {
        let mut s = Session::new();
        for m in moves {
            tap(&mut s, &m[..2], &m[2..4]);
        }
        s
    }

    /// Três meios-lances jogados (1.e4 e5 2.Cf3), revisando a posição após 1.e4.
    fn reviewing_after_e4() -> Session {
        let mut s = played(&["e2e4", "e7e5", "g1f3"]);
        s.set_review_ply(Some(1));
        s
    }

    #[test]
    fn moving_a_piece_in_review_starts_the_study_line_and_never_writes_the_game() {
        let mut s = reviewing_after_e4();
        let events = s.game().events().len();
        let snapshot = s.snapshot().clone();
        assert!(!s.studying());
        tap(&mut s, "c7", "c5");
        assert!(s.studying());
        let line = s.study_line().unwrap();
        assert_eq!(line.base_ply(), 1, "parte da posição revisada");
        assert_eq!(line.moves().len(), 1);
        assert_eq!(line.moves()[0].san, "c5");
        assert_eq!(line.cursor(), 1);
        // O tabuleiro mostra a posição do estudo; a Partida não muda.
        assert_eq!(
            s.review().unwrap().position.piece_at(sq("c5")),
            Some((Color::Black, Piece::Pawn))
        );
        assert_eq!(s.game().events().len(), events);
        assert_eq!(s.snapshot(), &snapshot);
    }

    #[test]
    fn an_illegal_move_is_refused_and_does_not_leave_the_study() {
        let mut s = reviewing_after_e4();
        // Em Revisão, Lance ilegal não inicia o estudo.
        tap(&mut s, "e7", "e3");
        assert!(!s.studying());
        tap(&mut s, "c7", "c5");
        let line = s.study_line().unwrap().clone();
        // No estudo, a peça volta à origem e a linha fica como estava.
        s.take_hint();
        tap(&mut s, "b1", "b4");
        assert_eq!(s.study_line(), Some(&line));
        assert_eq!(
            s.take_hint().map(|h| h.square),
            Some(sq("b1")),
            "a peça volta à casa de origem"
        );
        // Mover a peça do lado sem a vez (agora é das Brancas) também não faz nada.
        tap(&mut s, "b8", "c6");
        assert_eq!(s.study_line(), Some(&line));
        assert!(s.studying());
    }

    #[test]
    fn study_here_enters_the_study_from_the_live_position() {
        let mut s = played(&["e2e4", "e7e5"]);
        let events = s.game().events().len();
        assert_eq!(s.study_here(), Ok(()));
        assert!(s.studying());
        let line = s.study_line().unwrap();
        assert!(line.moves().is_empty());
        assert_eq!(line.base_ply(), 2, "parte da posição ao vivo");
        assert!(line.is_at_start() && line.is_at_end());
        // Mover uma peça já vai para a linha.
        tap(&mut s, "g1", "f3");
        assert_eq!(s.study_line().unwrap().moves()[0].san, "Nf3");
        assert_eq!(s.game().events().len(), events);
        assert_eq!(s.snapshot().history.len(), 2, "a Partida não andou");
    }

    #[test]
    fn study_here_from_a_reviewed_position_starts_at_that_position() {
        let mut s = played(&["e2e4", "e7e5", "g1f3"]);
        s.set_review_ply(Some(2));
        assert_eq!(s.study_here(), Ok(()));
        assert_eq!(s.study_line().unwrap().base_ply(), 2);
    }

    #[test]
    fn study_is_refused_with_a_reason_in_competitive_play_online_and_spectator() {
        use crate::study::StudyRefusal;
        // Simulação FIDE em andamento: o gesto numa Revisão não faz nada e a Ação recusa.
        let mut s = competitive(PolicyKind::FideSimulation);
        tap(&mut s, "e2", "e4");
        s.press_clock();
        s.set_review_ply(Some(0));
        assert_eq!(s.study_refusal(), Some(StudyRefusal::Competitive));
        tap(&mut s, "d2", "d4");
        assert!(!s.studying());
        assert_eq!(s.study_here(), Err(StudyRefusal::Competitive));
        assert!(!s.studying());

        // Eliminação Imediata, o mesmo.
        let s = competitive(PolicyKind::SuddenElimination);
        assert_eq!(s.study_refusal(), Some(StudyRefusal::Competitive));

        // Partida online.
        let mut s = online_session(&["e2e4"]);
        s.set_review_ply(Some(0));
        assert_eq!(s.study_here(), Err(StudyRefusal::Online));
        tap(&mut s, "d2", "d4");
        assert!(!s.studying());

        // Modo espectador.
        let mut s = Session::new();
        assert!(s.watch(&watched_engine_game()));
        assert_eq!(s.study_here(), Err(StudyRefusal::Spectator));
    }

    #[test]
    fn study_is_allowed_in_assisted_and_in_finished_competitive_games() {
        let mut s = played(&["e2e4"]);
        assert_eq!(s.study_refusal(), None);
        assert_eq!(s.study_here(), Ok(()));

        let mut s = competitive(PolicyKind::FideSimulation);
        tap(&mut s, "e2", "e4");
        s.press_clock();
        s.command(Command::Resign { side: Color::Black });
        assert!(s.snapshot().outcome.is_some());
        s.set_review_ply(Some(1));
        tap(&mut s, "d7", "d5");
        assert!(s.studying(), "Partida terminada: o gesto inicia o estudo");
        assert_eq!(s.study_line().unwrap().moves()[0].san, "d5");
    }

    /// Partida da Engine online, a que o modo espectador mostra.
    fn watched_engine_game() -> Game {
        use chess_game::{OnlineGame, OnlinePlayer, Variant};
        let setup = GameSetup::online(
            OnlineGame {
                provider: "lichess-bot".into(),
                remote_id: "En9ineQ1".into(),
                local_color: Color::White,
                opponent: chess_game::Opponent::Human,
                white: OnlinePlayer {
                    name: "Motor".into(),
                    rating: None,
                },
                black: OnlinePlayer {
                    name: "Salma".into(),
                    rating: None,
                },
                rated: false,
                days_per_move: None,
            },
            Variant::Standard,
            None,
        )
        .unwrap();
        Game::new(setup)
    }

    #[test]
    fn a_training_exercise_session_has_no_study_mode() {
        let mut s = played(&["e2e4", "e7e5"]);
        s.mark_exercise();
        s.set_review_ply(Some(1));
        assert_eq!(
            s.study_refusal(),
            Some(crate::study::StudyRefusal::Exercise)
        );
        tap(&mut s, "e7", "e5");
        assert!(!s.studying(), "a apresentação do Treino é só leitura");
    }

    #[test]
    fn navigation_walks_inside_the_line_and_stops_at_the_starting_point() {
        let mut s = reviewing_after_e4();
        tap(&mut s, "c7", "c5"); // 1...c5
        tap(&mut s, "g1", "f3"); // 2.Cf3
        tap(&mut s, "d7", "d6"); // 2...d6
        assert_eq!(s.study_line().unwrap().cursor(), 3);

        s.study_step_back();
        assert_eq!(s.study_line().unwrap().cursor(), 2);
        assert_eq!(s.review().unwrap().last_move.as_ref().unwrap().san, "Nf3");
        assert_eq!(
            s.review().unwrap().position.piece_at(sq("d6")),
            None,
            "a posição mostrada é a do ponto da linha"
        );
        s.study_step_back();
        s.study_step_back();
        // O primeiro Lance da linha desfeito: a posição de onde ela partiu, ainda no estudo.
        assert_eq!(s.study_line().unwrap().cursor(), 0);
        assert!(s.studying());
        assert_eq!(s.review().unwrap().ply, 1);
        assert_eq!(s.review().unwrap().last_move.as_ref().unwrap().san, "e4");
        assert_eq!(s.review().unwrap().position.piece_at(sq("c5")), None);
        s.study_step_back();
        assert!(
            s.studying(),
            "anterior no ponto de partida não sai do estudo"
        );
        assert_eq!(s.study_line().unwrap().cursor(), 0);

        s.study_step_forward();
        assert_eq!(s.study_line().unwrap().cursor(), 1);
        s.study_to_end();
        assert_eq!(s.study_line().unwrap().cursor(), 3);
        s.study_step_forward();
        assert_eq!(s.study_line().unwrap().cursor(), 3, "o fim da linha para");
        s.study_to_start();
        assert_eq!(s.study_line().unwrap().cursor(), 0);
        s.study_set_cursor(2);
        assert_eq!(s.study_line().unwrap().cursor(), 2);
        s.study_set_cursor(99);
        assert_eq!(s.study_line().unwrap().cursor(), 3, "fora da linha é o fim");
    }

    #[test]
    fn a_new_move_in_the_middle_of_the_line_replaces_the_rest() {
        let mut s = reviewing_after_e4();
        tap(&mut s, "c7", "c5");
        tap(&mut s, "g1", "f3");
        tap(&mut s, "d7", "d6");
        s.study_set_cursor(1); // depois de 1...c5
        tap(&mut s, "b1", "c3"); // 2.Cc3 no lugar de 2.Cf3
        let line = s.study_line().unwrap();
        let sans: Vec<&str> = line.moves().iter().map(|m| m.san.as_str()).collect();
        assert_eq!(sans, ["c5", "Nc3"], "uma só linha: o resto foi descartado");
        assert_eq!(line.cursor(), 2);
        assert!(line.is_at_end());
    }

    #[test]
    fn leaving_the_study_restores_the_game_position_exactly() {
        let mut s = reviewing_after_e4();
        let snapshot = s.snapshot().clone();
        let events = s.game().events().len();
        tap(&mut s, "c7", "c5");
        tap(&mut s, "g1", "f3");
        s.leave_study();
        assert!(!s.studying());
        assert!(s.study_line().is_none());
        assert!(s.review().is_none(), "volta à posição de jogo, ao vivo");
        assert!(!s.showing_variation());
        assert_eq!(s.snapshot(), &snapshot);
        assert_eq!(s.game().events().len(), events);
        // Os gestos voltam a jogar a Partida de verdade (a vez é das Pretas).
        tap(&mut s, "b8", "c6");
        assert_eq!(s.snapshot().history.len(), 4);
        // Sair sem estudo não faz nada.
        s.leave_study();
        assert_eq!(s.snapshot().history.len(), 4);
    }

    #[test]
    fn returning_from_the_study_goes_back_to_the_move_it_started_from() {
        // Estudo ligado numa Revisão (meio-lance 1 de 4): voltar à Partida devolve a Revisão
        // do meio-lance 1, não a posição ao vivo.
        let mut s = played(&["e2e4", "e7e5", "g1f3", "b8c6"]);
        s.set_review_ply(Some(1));
        s.study_here().unwrap();
        assert!(!s.study_started_at_the_end());
        tap(&mut s, "e7", "e5");
        tap(&mut s, "g1", "f3");
        let events = s.game().events().len();
        s.return_from_study();
        assert!(!s.studying());
        assert_eq!(s.review().map(|r| r.ply), Some(1), "o Lance de onde partiu");
        assert!(!s.showing_variation());
        assert_eq!(s.game().events().len(), events, "a Partida não andou");
        assert_eq!(s.snapshot().history.len(), 4);
    }

    #[test]
    fn leaving_the_study_to_the_end_goes_to_the_live_position_wherever_it_started() {
        let mut s = played(&["e2e4", "e7e5", "g1f3", "b8c6"]);
        s.set_review_ply(Some(1));
        s.study_here().unwrap();
        tap(&mut s, "e7", "e5");
        s.leave_study();
        assert!(!s.studying());
        assert!(s.review().is_none(), "o fim da Partida, ao vivo");
    }

    #[test]
    fn returning_from_a_study_that_started_live_lands_on_the_live_position() {
        let mut s = played(&["e2e4", "e7e5"]);
        s.study_here().unwrap();
        assert!(s.study_started_at_the_end());
        tap(&mut s, "g1", "f3");
        s.return_from_study();
        assert!(!s.studying());
        assert!(s.review().is_none());
        // Sem estudo, nada acontece.
        s.return_from_study();
        assert!(s.review().is_none());
    }

    #[test]
    fn the_start_stays_the_return_point_when_the_game_advances_during_the_study() {
        // Estudo ligado ao vivo; a Engine joga durante o estudo: "Voltar à Partida" mostra o
        // Lance de onde partiu (Revisão), e "Ir para o final" vai ao Lance novo (ao vivo).
        let mut s = engine_game_as_black();
        tap(&mut s, "e2", "e4");
        s.study_here().unwrap();
        assert!(s.study_started_at_the_end());
        engine_plays(&mut s, "e7e5");
        assert!(s.study_game_advanced());
        assert!(!s.study_started_at_the_end());
        s.return_from_study();
        assert!(!s.studying());
        assert_eq!(s.review().map(|r| r.ply), Some(1));
        s.study_here().unwrap();
        s.leave_study();
        assert!(s.review().is_none());
    }

    #[test]
    fn replacing_the_game_clears_the_study() {
        let new_game = |s: &mut Session| s.start(&NewGameConfig::for_policy(PolicyKind::Assisted));
        let other_game = |s: &mut Session| {
            s.open_game(Game::new(GameSetup::standard(PolicyKind::Assisted)));
        };
        let fen = |s: &mut Session| {
            s.load_fen("4k3/8/8/8/8/8/4P3/4K3 w - - 0 1").unwrap();
        };
        let library = |s: &mut Session| {
            s.study_from_fen("4k3/8/8/8/8/8/4P3/4K3 w - - 0 1").unwrap();
        };
        let actions: [&dyn Fn(&mut Session); 4] = [&new_game, &other_game, &fen, &library];
        for replace in actions {
            let mut s = reviewing_after_e4();
            tap(&mut s, "c7", "c5");
            assert!(s.studying());
            replace(&mut s);
            assert!(!s.studying());
            assert!(s.review().is_none());
        }
    }

    #[test]
    fn navigating_the_plain_review_ends_the_study() {
        let mut s = reviewing_after_e4();
        tap(&mut s, "c7", "c5");
        s.set_review_ply(Some(99));
        assert!(s.studying(), "ply inválido é ignorado e não sai do estudo");
        s.study_to_start();
        s.set_review_ply(Some(1));
        assert!(
            !s.studying(),
            "mesmo o ponto de partida: a Revisão comum volta"
        );
        assert_eq!(s.review().unwrap().ply, 1);
        tap(&mut s, "c7", "c5");
        s.set_review_ply(Some(2));
        assert!(!s.studying(), "clicar num Lance da Partida deixa o estudo");
        assert_eq!(s.review().unwrap().ply, 2);
        tap(&mut s, "c7", "c5");
        s.set_review_ply(None);
        assert!(!s.studying());
        assert!(s.review().is_none());
    }

    #[test]
    fn nothing_of_the_study_is_recorded_in_the_log_the_notes_or_the_pgn() {
        let mut s = reviewing_after_e4();
        let mut notes = crate::study::StudyNotes::loaded(
            s.epoch(),
            std::collections::BTreeMap::from([(1, "Abertura do rei".to_owned())]),
        );
        let notes_before = notes.clone();
        let exported = |s: &Session, notes: &crate::study::StudyNotes| {
            s.export_pgn(true, &notes.export(s.epoch()))
        };
        let pgn_before = exported(&s, &notes);
        let events_before = s.game().events().to_vec();

        tap(&mut s, "c7", "c5");
        tap(&mut s, "g1", "f3");
        s.study_step_back();
        assert_eq!(exported(&s, &notes), pgn_before, "durante o estudo");
        assert_eq!(s.game().events(), events_before.as_slice());
        s.leave_study();
        assert_eq!(exported(&s, &notes), pgn_before, "depois de voltar");
        assert_eq!(s.game().events(), events_before.as_slice());
        notes.follow(s.epoch());
        assert_eq!(notes, notes_before);
        assert!(
            !pgn_before.contains("c5"),
            "a Linha de estudo nunca vai ao PGN"
        );
    }

    /// A Engine adversária joga `uci` na Partida, como o faz `tick_engine` (sem processo UCI).
    fn engine_plays(s: &mut Session, uci: &str) {
        let at = s.now();
        s.game
            .handle(Command::EngineMove { uci: uci.into() }, at)
            .unwrap();
        s.game_advanced_by_engine();
    }

    fn engine_game_as_black() -> Session {
        let seat = EngineSeat {
            color: Color::Black,
            elo: 1500,
        };
        let setup = GameSetup::standard(PolicyKind::Assisted).with_engine(seat);
        Session::from_game(Game::new(setup))
    }

    #[test]
    fn the_engine_keeps_playing_the_game_while_the_study_stays_and_the_session_says_so() {
        let mut s = engine_game_as_black();
        tap(&mut s, "e2", "e4");
        s.study_here().unwrap();
        tap(&mut s, "d7", "d5"); // no estudo as Pretas jogam, mesmo sendo a vez da Engine
        assert!(!s.study_game_advanced());

        engine_plays(&mut s, "e7e5");
        // A Partida entrou o Lance da Engine; o estudo continua como estava.
        assert_eq!(s.snapshot().history.len(), 2);
        assert_eq!(s.game().snapshot().history[1].san, "e5");
        assert!(s.studying());
        assert_eq!(s.study_line().unwrap().moves().len(), 1);
        assert_eq!(s.study_line().unwrap().base_ply(), 1);
        assert!(
            s.study_game_advanced(),
            "a faixa avisa: Lance novo na Partida"
        );

        // O aviso some com o estudo, e um estudo novo parte da Partida de agora.
        s.leave_study();
        assert!(!s.study_game_advanced());
        s.study_here().unwrap();
        assert!(!s.study_game_advanced());
        assert_eq!(s.study_line().unwrap().base_ply(), 2);
    }

    /// Um peão branco em a7 pronto para promover e o Rei de cada lado.
    fn promoting_study() -> Session {
        let mut s = Session::new();
        s.load_fen("4k3/P7/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        s.study_here().unwrap();
        s
    }

    #[test]
    fn promotion_in_the_study_uses_the_same_chooser_and_the_result_goes_to_the_line() {
        let mut s = promoting_study();
        assert_eq!(s.promotion_pending(), None);
        tap(&mut s, "a7", "a8");
        // O seletor abre; a linha ainda não tem o Lance e a Partida não sabe de nada.
        let pending = s.promotion_pending().unwrap();
        assert_eq!((pending.from, pending.to), (sq("a7"), sq("a8")));
        assert!(s.study_line().unwrap().moves().is_empty());
        assert!(s.snapshot().provisional.is_none());
        let pieces = s.study_pending_pieces().unwrap();
        assert!(pieces.contains(&(sq("a8"), Color::White, Piece::Pawn)));
        assert!(!pieces.iter().any(|(sq_, ..)| *sq_ == sq("a7")));
        // Esc retrata: o peão volta à casa e o seletor fecha, sem sair do estudo.
        s.gesture(GestureEvent::Escape);
        assert_eq!(s.promotion_pending(), None);
        assert!(s.studying() && s.study_line().unwrap().moves().is_empty());

        tap(&mut s, "a7", "a8");
        s.command(Command::ChoosePromotion {
            piece: Piece::Knight,
        });
        assert_eq!(s.promotion_pending(), None);
        let line = s.study_line().unwrap();
        assert_eq!(line.moves().len(), 1);
        assert_eq!(line.moves()[0].san, "a8=N");
        assert_eq!(
            s.review().unwrap().position.piece_at(sq("a8")),
            Some((Color::White, Piece::Knight))
        );
        assert!(s.game().events().iter().all(|e| !matches!(
            e.kind,
            EventKind::PromotionPending { .. } | EventKind::MoveCompleted { .. }
        )));
    }

    #[test]
    fn always_queen_promotes_in_the_study_without_the_chooser() {
        let mut s = promoting_study();
        s.set_always_queen(true);
        tap(&mut s, "a7", "a8");
        assert_eq!(s.promotion_pending(), None);
        assert_eq!(s.study_line().unwrap().moves()[0].san, "a8=Q+");
        // Ligar a opção com o seletor aberto promove a dama na hora.
        let mut s = promoting_study();
        tap(&mut s, "a7", "a8");
        assert!(s.promotion_pending().is_some());
        s.set_always_queen(true);
        assert_eq!(s.study_line().unwrap().moves()[0].san, "a8=Q+");
    }

    #[test]
    fn a_promotion_can_start_the_study_from_a_review() {
        let mut s = Session::new();
        s.load_fen("4k3/P7/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        tap(&mut s, "e1", "e2");
        s.set_review_ply(Some(0));
        tap(&mut s, "a7", "a8");
        assert!(s.promotion_pending().is_some());
        assert!(
            !s.studying(),
            "o estudo começa com o Lance, depois da escolha"
        );
        s.command(Command::ChoosePromotion { piece: Piece::Rook });
        assert_eq!(s.study_line().unwrap().moves()[0].san, "a8=R+");
        assert_eq!(s.study_line().unwrap().base_ply(), 0);
    }

    #[test]
    fn the_board2d_panel_gestures_go_to_the_study_and_do_nothing_in_a_plain_review() {
        let mut s = reviewing_after_e4();
        let plies = s.snapshot().history.len();
        // Revisão comum: o gesto do painel 2D continua sem efeito (não inicia estudo).
        for event in [down("c7"), up("c7"), down("c5"), up("c5")] {
            s.gesture_from_panel(event);
        }
        assert!(!s.studying());
        // Em estudo, o gesto do painel vai para a Linha de estudo.
        s.study_here().unwrap();
        for event in [down("c7"), up("c7"), down("c5"), up("c5")] {
            s.gesture_from_panel(event);
        }
        assert_eq!(s.study_line().unwrap().moves()[0].san, "c5");
        assert_eq!(s.snapshot().history.len(), plies, "a Partida não andou");
        // Sem Revisão nem estudo, joga a Partida como sempre.
        s.leave_study();
        for event in [down("b8"), up("b8"), down("c6"), up("c6")] {
            s.gesture_from_panel(event);
        }
        assert_eq!(s.snapshot().history.len(), plies + 1);
    }

    #[test]
    fn escape_cancels_a_gesture_first_and_only_then_leaves_the_study() {
        let mut s = played(&["e2e4", "e7e5"]);
        s.study_here().unwrap();
        // Peça selecionada: o primeiro Esc só a solta, o estudo fica.
        feed(&mut s, &[down("g1"), up("g1")]);
        s.escape();
        assert!(s.studying(), "o Esc cancelou o gesto");
        // Sem gesto em andamento, o Esc volta à Partida.
        s.escape();
        assert!(!s.studying());
        assert!(s.review().is_none());
        assert_eq!(s.snapshot().history.len(), 2, "a Partida não andou");
    }

    #[test]
    fn escape_with_a_promotion_pending_retracts_it_and_keeps_the_study() {
        let mut s = promoting_study();
        tap(&mut s, "a7", "a8");
        assert!(s.promotion_pending().is_some());
        s.escape();
        assert!(s.promotion_pending().is_none());
        assert!(s.studying());
        s.escape();
        assert!(!s.studying());
    }

    #[test]
    fn escape_outside_the_study_changes_nothing_but_the_gesture() {
        let mut s = played(&["e2e4"]);
        s.set_review_ply(Some(0));
        s.escape();
        assert_eq!(s.review().map(|r| r.ply), Some(0), "a Revisão fica");
    }
}

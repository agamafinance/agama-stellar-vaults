# Alertes

Le keeper et le watchdog envoient leurs alertes dans le groupe Telegram « Agama · Stellar Testnet » (mainnet : « Agama · Stellar Mainnet », même bot `@agama_alerts_bot`). Ce document dit
comment les lire. Le code est dans [`scripts/alert.py`](../scripts/alert.py) et les tests dans
[`scripts/tests/test_alert.py`](../scripts/tests/test_alert.py).

## Qui envoie quoi

| Machine | Fly app | Rôle | Préfixe des messages |
| --- | --- | --- | --- |
| Keeper | `agama-keeper-testnet` | publie le prix, propose les valorisations, remet les agUSD et les USDC réglés, envoie et rapatrie l'argent (toutes les 15 min) | `Agama testnet · keeper` |
| Watchdog | `agama-guardian-testnet` | surveille et gèle si besoin (clé du guardian), vérifie et règle les valorisations (clé du settler) (toutes les 5 min) | `Agama testnet · watchdog` |
| Surveillance mainnet | `agama-monitor-mainnet` | tant que le vault mainnet est fermé : vérifie propriétaires, rôles, code, plafond, USDC et multisigs, sans aucune clé (toutes les 15 min) | `Agama mainnet · surveillance` |
| Keeper mainnet | `agama-keeper-mainnet` | propose la valeur du vault et livre les demandes réglées, surveille la machine de surveillance (toutes les 2 min) | `Agama mainnet · keeper` |
| Settler mainnet | `agama-settler-mainnet` | recalcule la valeur et la règle si elle concorde (toutes les 2 min) | `Agama mainnet · settler` |
| Prix mainnet | `agama-price-mainnet` | publie le prix des CETES (toutes les heures) | `Agama mainnet · prix` |

Sur testnet, le keeper et le watchdog regardent en partie les mêmes choses (concordance du Safe, prix). C'est voulu : si le keeper
est compromis ou arrêté, le watchdog voit encore le problème et peut geler.

## Les trois niveaux

| Message | Ce que ça veut dire | Rappel tant que ça dure |
| --- | --- | --- |
| 🔴 **URGENT** | Quelqu'un doit agir maintenant : le vault est gelé, une machine est arrêtée, un prix est faux. Notification sonore. | toutes les heures |
| 🟠 **À surveiller** | À regarder dans la journée : solde bas, transfert bloqué, étape en échec. | toutes les 6 h |
| ℹ️ **Info** | Rien à faire : démarrage d'une machine, baisse de prix retenue un tour pour confirmation. Sans son. | jamais |
| ✅ **Résolu** | Un problème signalé a disparu (deux tours propres de suite). Sans son. | — |

Chaque alerte a la même forme :

```
🔴 URGENT · Agama testnet · watchdog
Le Safe et l'adaptateur ne concordent pas (depuis 1 h 00)

L'adaptateur sur Stellar compte plus de parts du fonds que le Safe n'en détient sur Ethereum, depuis
plusieurs tours. Si ça dure, le guardian gèle tout.

À faire : Vérifier le Safe sur Etherscan et le cycle partenaire (un rachat en cours ?).

Détail : reconcile: Safe holds 780.1 shares, adapter 786.5 units ... (round 2/24)
```

La ligne « Détail » est la ligne technique du log, en anglais, pour qui enquête. « (depuis …) » apparaît sur les
rappels.

## Le rapport quotidien

Une fois par jour, le keeper envoie un rapport sans son :

```
✅ Rapport quotidien · Agama testnet · keeper
Aucun problème en cours.

Valeur du vault : 1 503.21 USDC (dont 2.10 en caisse)
Prix de l'agUSD : 1.000412 USDC
Prix de la part du fonds : 1.0123000, publié il y a 12 min
Safe 786.493487 parts, adaptateur 786.493487 unités : concordent
Demandes en attente : 200.00 USDC de dépôts, 0.00 agUSD de rachats
XLM le plus bas : 9 812.40 (reporter)
```

S'il reste des problèmes en cours, le rapport commence par 🟠 et les liste. **Pas de rapport pendant plus d'un
jour = le keeper est arrêté** (healthchecks.io prévient aussi par mail quand ses pings s'arrêtent).

## L'activité : qui dépose, qui sort, combien

En plus des alertes, le keeper suit les événements du vault ([`scripts/activity.py`](../scripts/activity.py), à
chaque tour, donc toutes les 15 min au plus) :

- **tout de suite, avec son** : une demande de dépôt ou de rachat de 1 000 USDC ou plus (`ACTIVITY_BIG_USDC`) ;

```
💰 Demande de dépôt · Agama testnet
50 000.00 USDC par GALI…BBBB
Les agUSD seront remis au prochain règlement (testnet : environ 1 h ; mainnet : à la prochaine NAV du fonds, une fois par semaine).
https://stellar.expert/explorer/testnet/tx/…
```

- **toutes les heures, sans son, seulement s'il s'est passé quelque chose** (`ACTIVITY_DIGEST_SECS`) : le
  résumé de la période, avec les demandes de dépôt et de rachat par adresse (les 5 plus grosses), les annulations, ce
  qui a été réglé, ce qui attend encore et la valeur du vault.

```
📊 Activité · Agama testnet
Période : 1 h 00

Demandes de dépôt : 2, total 50 200.00 USDC
  • GALI…BBBB : 50 000.00 USDC
  • GBOB…CCCC : 200.00 USDC
Demandes de rachat : 1, total 150.00 agUSD
  • GBOB…CCCC : 150.00 agUSD
Rachats réglés : 1, total 151.00 USDC

Demandes d'entrée 50 200.00 USDC, de sortie ≈ 150.00 USDC
Valeur du vault maintenant : 50 100.00 USDC
En attente de règlement : 200.00 USDC de dépôts, 0.00 agUSD de rachats
```

- **une fois par 24 h, sans son, même un jour calme** (`ACTIVITY_DAY_SECS`) : le récap de la journée. Ce qui est
  entré, ce qui est sorti (compté au règlement, pas à la demande), le solde net, et la variation de la valeur du vault séparée en flux
  (entrées moins sorties) et rendement (ce que le fonds a rapporté).

```
🗓️ Récap 1 j 0 h · Agama testnet

Entré : 50 200.00 USDC (2 demandes, 2 déposants)
Sorti : 151.00 USDC (1 règlement)
Solde net : +50 049.00 USDC
Demandes de rachat : 1, ≈ 150.00 USDC

Valeur du vault : 1 000.00 USDC → 51 060.00 USDC (+50 060.00 USDC)
  dont flux +50 049.00 USDC, rendement +11.00 USDC
Prix de l'agUSD : 1.000000 → 1.003143 (+31.4 bp)
```

Ce qui n'y figure pas : la remise des agUSD et des USDC réglés (déjà comptés au règlement), les dépôts
et rachats synchrones (fermés au lancement), les achats et ventes d'agUSD dans la pool agUSD/USDC (ce ne sont pas des
événements du vault) et les transferts d'agUSD entre personnes. Les seuils se changent sans redéployer le code :
`fly secrets set ACTIVITY_BIG_USDC=5000 -a agama-keeper-testnet`.

## Une machine arrêtée

Une machine arrêtée ou bloquée n'envoie rien elle-même. Sur mainnet, les machines se surveillent donc entre elles par le
réseau privé de Fly ([`scripts/beat.py`](../scripts/beat.py)) : la surveillance interroge le keeper, le settler et le prix,
toutes les minutes, et le keeper interroge la surveillance toutes les 2 min. Sans réponse, ou sans tour terminé depuis
trop longtemps, et après 10 min de marge pour un déploiement, c'est 🔴 `machine.down`. « Résolu » part après deux
réponses correctes de suite.

Si tout Fly tombe, ou si Telegram refuse nos messages, seul un contrôle extérieur peut le dire : la surveillance envoie
un ping à healthchecks.io (secret `HEALTHCHECK_URL`) après chaque tour complet, et seulement si Telegram répond.

## Ce qui ne déclenche pas d'alerte, et pourquoi

- **Un écart d'un seul tour entre le Safe et l'adaptateur.** Lors d'un achat de parts, l'ordre est exécuté sur
  Ethereum puis enregistré sur Stellar. Une lecture qui tombe entre les deux voit un écart qui n'existe pas. Le
  keeper lit maintenant Stellar avant Ethereum, ce qui élimine ce cas, et l'alerte ne part qu'au 2e tour de suite.
  Le gel, lui, reste à 24 tours (2 h) pour le watchdog.
- **Une erreur réseau passagère** (limite de requêtes, timeout, 429, 502/503/504) : envoyée seulement si elle
  revient dans l'heure. Les alertes 🔴 ne sont jamais retenues.
- **« step exited 1 » après une alerte** : l'alerte de l'étape dit déjà ce qui s'est passé. Si une étape plante
  sans rien dire, l'alerte « Une étape s'est arrêtée en erreur » part avec ses dernières lignes de log.
- **Les `WARN`** restent dans les logs Fly.

## Testnet : le plafond journalier du Safe

Le Safe n'autorise le bot qu'à un montant par jour et par sens (Zodiac Roles : 500 000 USDC pour les achats,
500 000 pour les sorties, sur Sepolia ; sur le mainnet, le rôle du bot n'autorise encore rien). Si un sens atteint son plafond, ce sens du cycle
partenaire attend que le plafond se recharge : c'est l'alerte 🟠 `partner.allowance`. Les achats n'empêchent jamais
une sortie.

## Les valorisations : proposer, vérifier, régler

Les dépôts et les rachats sont des demandes, servies quand une valorisation est réglée
([ASYNC_VAULT.md](ASYNC_VAULT.md)). Le keeper propose un chiffre, le watchdog le recalcule de son côté avec la NAV
publiée par le partenaire, et ne règle que si les deux concordent à 10 bps près (`TOLERANCE_BPS`).

| Ce qui se passe | Alerte |
| --- | --- |
| Le watchdog trouve un autre chiffre | 🔴 `valuation.mismatch` |
| Le vault refuse la proposition : trop loin de sa propre valeur (`max_nav_gap_bps`) | 🔴 `valuation.gap` |
| Le vault la refuse pour une autre raison (garde-fous, pause) | 🔴 `valuation.refused` |
| Proposée depuis plus d'1 h (12 h sur le mainnet) et toujours pas réglée (`SETTLE_DELAY`) | 🔴 `valuation.pending` |
| Le watchdog n'a pas pu vérifier, ou sa transaction est refusée | 🟠 `settle.failed` |
| Mainnet : la transaction de règlement attend les signatures du multisig (fichier joint) | 🔴 `settle.sign` |
| La valeur ne concorde plus après l'envoi du fichier | 🔴 `settle.dont_sign` |
| Proposition remplacée plus de 3 fois sans règlement (nouvelles NAV) | 🟠 `valuation.replaced` |
| Une valorisation est due mais le keeper la retient depuis plus d'1 h | 🟠 `valuation.held` |
| Un rachat attend des USDC depuis plus de 3 jours (8 sur le mainnet, `REDEEM_WAIT_DAYS`) | 🟠 `redeem.waiting` |
| Un versement à un déposant échoue deux tours de suite | 🟠 `claim.failed` |

Si le partenaire publie sa NAV entre la proposition et la vérification, le watchdog refuse (`valuation.mismatch`) et le
keeper propose le nouveau chiffre à son tour suivant, sans intervention.

`valuation.mismatch` et `settle.failed` viennent du watchdog, les autres du keeper. Un rachat payé en partie n'est pas
une alerte : le reste est payé aux règlements suivants, les plus anciens d'abord.

## Les RPC Ethereum

Le keeper et le watchdog lisent la NAV du fonds et le Safe sur Ethereum par plusieurs RPC à la fois (6 en
testnet, `partner.rpcs` du fichier de déploiement ; le watchdog peut avoir les siens avec `WATCH_RPCS`), et
n'acceptent une lecture que si au moins 3 répondent la même chose. À chaque tour, ils comptent ceux qui répondent :

- un seul RPC en panne : une ligne `WARN` dans les logs (les RPC publics ratent des requêtes) ; s'il est encore en
  panne au bout de 6 h, 🟠 `rpc.down` ;
- deux RPC ou plus en panne en même temps : 🟠 `rpc.down` tout de suite ;
- plus que le minimum (3) ou moins : 🔴 `rpc.low`. Un de plus qui tombe et la NAV n'est plus lue : plus de prix
  relayé, plus de valorisation proposée ni réglée.

Le message liste les RPC en panne et depuis combien de temps ; « Résolu » part quand ils répondent de nouveau.

Quand les RPC répondent mais pas pareil (un nœud en retard d'un bloc ou sur une branche courte), le keeper relit
une fois 15 s plus tard. Si le désaccord reste, c'est 🟠 `nav.read`, et le détail regroupe les RPC par réponse
(`hash 0x86ab…: publicnode, tenderly, …; hash 0x1f00…: drpc`) pour voir lequel est à part.

Les RPC payants ont leur clé dans l'URL. Les messages et les logs ne gardent que le nom du fournisseur
(`https://eth-mainnet.g.alchemy.com/…`), jamais la clé. Un même fournisseur listé deux fois ne compte qu'une fois
pour le minimum de 3.

## Catalogue

Chaque ligne `ALERT` des scripts porte un code entre crochets ; une ligne sans code connu arrive comme « Alerte non
classée » (à ajouter ici). Un test vérifie que chaque code utilisé est dans le catalogue et dans ce tableau.

| Code | Niveau | Message | À faire |
| --- | --- | --- | --- |
| `feed.halted` | URGENT | Le prix du fonds est gelé : le vault est gelé | Le multisig vérifie la NAV sur Ethereum, enregistre une éventuelle perte, puis force_price et unpause (docs/RUNBOOK.md). |
| `feed.empty` | URGENT | Le prix du fonds n'a jamais été ouvert | Le multisig ouvre le flux avec force_price à la NAV lue sur Ethereum. |
| `freeze.done` | URGENT | Le guardian a gelé le système | Comprendre la cause (détail ci-dessous), puis le multisig relance (docs/RUNBOOK.md). |
| `freeze.failed` | URGENT | Le gel automatique a échoué | Le multisig met en pause à la main (pause du vault et de l'engine, halt du flux). |
| `freeze.needed` | URGENT | Un gel est nécessaire | Vérifier que le watchdog tourne (c'est lui qui gèle), sinon le multisig met en pause. |
| `vault.valuation` | URGENT | Le vault ne sait plus calculer sa valeur | Lire le détail (souvent un prix périmé ou gelé) et suivre le runbook. |
| `recon.gap` | URGENT | Le Safe et l'adaptateur ne concordent pas | Vérifier le Safe sur Etherscan et le cycle partenaire (un rachat en cours ?). |
| `recon.small` | À surveiller | Petit écart entre le Safe et l'adaptateur | Comparer les parts du Safe et les unités de l'adaptateur. |
| `recon.flight` | À surveiller | Un rachat chez le partenaire dure anormalement | Regarder l'état du cycle partenaire et l'ordre chez le partenaire. |
| `recon.state` | À surveiller | État du cycle partenaire illisible | Inspecter /data/cycle-state.json sur la machine du keeper. |
| `cctp.recipient` | URGENT | Un transfert CCTP vise une autre adresse que la nôtre | Vérifier d'où vient ce transfert (adaptateur mal configuré ou tentative). |
| `cctp.failed` | À surveiller | Un transfert CCTP n'a pas pu être finalisé | Le relais réessaie à chaque tour ; si ça dure, vérifier l'ETH du relayer et l'attestation Circle. |
| `transit.stuck` | À surveiller | Des USDC sont en transit depuis trop longtemps | Regarder le cycle partenaire (ordre en attente ? fenêtre fermée ?). |
| `adapter.unbooked` | À surveiller | Des USDC reçus ne sont pas enregistrés | L'operator enregistre la réception (runbook). |
| `partner.queue_short` | URGENT | Des rachats attendent des USDC et il n'y a rien à racheter | Vérifier où est l'argent (en transit ? perte ?) avant toute autre action. |
| `nav.above` | URGENT | Le prix sur Stellar est au-dessus de la NAV du fonds | Vérifier la NAV sur Ethereum et le dernier prix publié (clé du reporter volée ?). |
| `nav.below` | À surveiller | Le prix sur Stellar est sous la NAV depuis longtemps | Vérifier que le keeper tourne et que ses RPC répondent. |
| `nav.jump` | À surveiller | La NAV du fonds a fait un saut | Vérifier la NAV chez le partenaire (un RPC qui répond faux ?). |
| `nav.stale` | URGENT | Le partenaire ne publie plus sa NAV | Contacter le partenaire. |
| `nav.read` | À surveiller | Lecture de la NAV impossible | Rien si c'est ponctuel ; si ça dure, le détail dit quel RPC répond autrement : le retirer de partner.rpcs (deployments/*.json) ou de WATCH_RPCS. |
| `price.age` | URGENT | Le prix du fonds va bientôt être trop vieux | Vérifier que le keeper publie (logs Fly) et que le reporter a des XLM. |
| `price.held` | Info | Baisse du prix détectée, en attente de confirmation | Rien. |
| `price.move` | À surveiller | Mouvement du prix du fonds publié | Vérifier que c'est cohérent avec ce que le partenaire annonce. |
| `price.source_old` | À surveiller | Prix refusé : source trop vieille | Rien si c'est ponctuel ; sinon vérifier les RPC. |
| `confirm.mismatch` | URGENT | Hausse de prix proposée qui ne correspond pas à la NAV | Vérifier la clé du reporter ; le multisig peut la retirer. |
| `confirm.failed` | À surveiller | La confirmation d'un prix a échoué | Lire le détail si ça se répète. |
| `oracle.reporter` | URGENT | La clé du keeper n'est plus autorisée à publier | Le multisig ajoute le reporter, ou corriger le secret AGV_REPORTER_TOML. |
| `watch.blind` | URGENT | Le watchdog ne voit plus rien | Lire les WARN du watchdog (fly logs -a agama-guardian-testnet) : remplacer les RPC en cause dans WATCH_RPCS, ou vérifier partner.matchingEngine dans le fichier de déploiement. |
| `rpc.low` | URGENT | Presque plus de RPC Ethereum | Remplacer les RPC en panne (liste ci-dessous) dans deployments/*.json partner.rpcs (keeper) ou WATCH_RPCS (watchdog), puis redéployer. |
| `rpc.down` | À surveiller | Des RPC Ethereum ne répondent plus | Remplacer les RPC en panne (liste ci-dessous) dans deployments/*.json partner.rpcs (keeper) ou WATCH_RPCS (watchdog). |
| `rpc.chain` | À surveiller | Un RPC Ethereum répond pour la mauvaise chaîne | Retirer ce RPC de PARTNER_RPCS ou WATCH_RPCS. |
| `bond.halted` | URGENT | Le prix de l'obligation Etherfuse est gelé | Le multisig vérifie le prix Etherfuse puis force_price. |
| `bond.sources` | À surveiller | Les sources de prix Etherfuse ne sont pas d'accord | Rien si c'est ponctuel. |
| `bond.stale` | À surveiller | Les sources de prix Etherfuse sont trop vieilles | Rien si c'est ponctuel. |
| `bond.late` | URGENT | Le prix de l'obligation Etherfuse n'est plus publié | Vérifier l'app Fly agama-price-mainnet, ou lancer scripts/bond_price.py à la main. |
| `bond.gap` | URGENT | Le prix de l'obligation sur Stellar n'est pas celui d'Etherfuse | Vérifier l'app Fly agama-price-mainnet. Si son prix est faux, sa clé est compromise : le multisig la retire. |
| `bond.config` | À surveiller | Le flux de l'obligation attend une confirmation | Le multisig règle set_guard avec confirm à false. |
| `keeper.down` | URGENT | Le keeper semble arrêté | fly status puis fly logs sur l'app du keeper ; redémarrer la machine. |
| `machine.down` | URGENT | Une machine mainnet est arrêtée ou bloquée | fly status puis fly logs sur l'app nommée dans le détail ; redémarrer la machine. |
| `app.down` | À surveiller | L'app ne répond plus | Ouvrir https://app.agama.finance/stellar ; si elle est cassée, regarder le dernier déploiement Vercel. |
| `share.moved` | URGENT | Le prix de l'agUSD a fait un saut | Regarder le dernier règlement et le prix des obligations. Si rien ne l'explique, le multisig met en pause. |
| `key.used` | URGENT | Une clé qui ne doit pas servir a signé | Si personne de l'équipe ne l'a fait, la clé est compromise : pause par le multisig, puis changer la clé. |
| `ttl.low` | URGENT | Un contrat va bientôt expirer sur Stellar | Le prolonger à la main (stellar contract extend), puis lire les logs du keeper. |
| `config.secret` | URGENT | Un secret manque : la machine ne tourne pas | fly secrets set sur l'application concernée, puis redémarrer. |
| `config.deployment` | URGENT | Fichier de déploiement incomplet | Corriger deployments/*.json et redéployer la machine. |
| `xlm.low` | À surveiller | Un compte de service manque de XLM | Envoyer des XLM au compte nommé dans le détail. |
| `adapter.unknown` | URGENT | Un placement inconnu est branché sur le vault | Si l'ajout est voulu, compléter deployments/*.json et redéployer les machines. Sinon, mettre en pause et le retirer avec le multisig. |
| `adapter.cap` | À surveiller | La répartition visée dépasse un plafond | Baisser la part dans deployments/*.json, ou relever le plafond avec le multisig. |
| `network.rent` | À surveiller | Le stockage devient cher sur Stellar | Recharger les comptes de service en XLM et suivre le vote des validateurs sur la cible. |
| `ttl.failed` | À surveiller | La prolongation d'un contrat a échoué | Réessaie demain ; si ça se répète, prolonger à la main (stellar contract extend). |
| `loss.budget` | À surveiller | Le budget de pertes est presque épuisé | Vérifier les derniers achats et ventes (prix, slippage). |
| `valuation.pending` | URGENT | Une valorisation proposée n'est pas réglée | Lire les alertes du watchdog (règlement refusé, écart de valorisation) et vérifier qu'il tourne ; sinon le multisig règle lui-même (docs/RUNBOOK.md, section 7). |
| `valuation.mismatch` | URGENT | La valorisation proposée ne correspond pas à celle du watchdog | Si ça dure plus de 30 min : comparer les deux chiffres du détail avec la NAV sur Ethereum. Si la proposition est fausse, changer la clé du keeper ; si elle est juste, le multisig règle (docs/RUNBOOK.md, section 7). |
| `valuation.replaced` | À surveiller | Une valorisation est reproposée sans cesse | Regarder pourquoi le watchdog ne règle pas (ses alertes, ses logs) et si la NAV du partenaire bouge vraiment aussi souvent. |
| `valuation.gap` | URGENT | Valorisation refusée : trop loin de la valeur calculée par le vault | Vérifier la NAV sur Ethereum et le prix sur Stellar. Une forte hausse se résorbe en 7 jours (lissage de l'oracle) ; si la NAV est juste, le multisig peut relever la borne avec set_max_nav_gap_bps. |
| `valuation.refused` | URGENT | Valorisation refusée par le vault | Lire le code d'erreur du détail. Si la variation est réelle (perte de crédit), le multisig propose avec owner_propose_valuation. |
| `valuation.held` | À surveiller | Une valorisation est due mais retenue | Lire la raison dans le détail (NAV en confirmation, RPC en désaccord, écart Safe/adaptateur, valorisation encore valide que le watchdog doit expirer). |
| `settle.failed` | À surveiller | Le règlement d'une valorisation n'a pas eu lieu | Rien si c'est ponctuel ; sinon lire la raison dans le détail : RPC de WATCH_RPCS, secret SETTLER_KEY, XLM du compte settler. |
| `settle.sign` | URGENT | Un règlement attend vos signatures | Chaque signataire, sur son ordinateur : python3 scripts/settle_ms.py sign <fichier> --deployment <déploiement> --ledger, puis passe le fichier signé au suivant ; le dernier ajoute --send. L'outil refuse un fichier qui ferait autre chose (docs/RUNBOOK.md, section 6). |
| `settle.dont_sign` | URGENT | NE PAS SIGNER le règlement en attente | Ne rien signer ni envoyer. Lire la raison dans le détail, puis attendre un nouveau fichier. |
| `redeem.waiting` | À surveiller | Des rachats attendent des USDC depuis plusieurs jours | Vérifier que le rachat chez le partenaire est parti (cycle partenaire, plafond du jour, fenêtre du partenaire). |
| `claim.failed` | À surveiller | Des versements aux déposants échouent | Lire le détail : souvent un compte sans trustline USDC, à prévenir. Il peut réclamer lui-même plus tard. |
| `closed.changed` | URGENT | Un réglage du système mainnet a changé | Si personne de l'équipe ne l'a fait, une clé est compromise : pause par le multisig, puis changer les clés. |
| `closed.open` | URGENT | Le plafond des dépôts a changé | Si personne de l'équipe ne l'a fait, le multisig remet set_max_cap à la valeur prévue. |
| `closed.deposit` | À surveiller | Un dépôt attend sur mainnet | Vérifier les apps Fly agama-keeper-mainnet et agama-settler-mainnet. |
| `closed.short` | URGENT | Le vault détient moins que sa valeur | Le multisig met en pause, puis chercher la transaction qui a sorti les USDC. |
| `closed.paused` | À surveiller | Un contrat mainnet est en pause | Vérifier que c'est voulu ; sinon le multisig relance avec unpause. |
| `closed.request` | À surveiller | Un retrait attend sur mainnet | Vérifier les USDC libres du vault, puis les apps Fly agama-keeper-mainnet et agama-settler-mainnet. |
| `health.error` | À surveiller | Un contrôle de santé a échoué | Lire le détail ; souvent un RPC. |
| `partner.allowance` | À surveiller | Plafond journalier du Safe atteint | Rien, sauf si des rachats attendent. |
| `partner.subscribe` | À surveiller | L'achat de parts chez le partenaire a échoué | Lire le détail si ça se répète. |
| `partner.redeem` | À surveiller | Le rachat chez le partenaire a échoué | Lire le détail si ça se répète. |
| `partner.preflight` | À surveiller | Le partenaire n'est pas utilisable | Lire le détail ; contacter le partenaire si ça dure. |
| `partner.booking` | URGENT | Impossible de savoir si une écriture sur Stellar est déjà passée | Lire les événements de l'adaptateur (stellar.expert) depuis le ledger indiqué ; si l'écriture est passée, mettre confirmed/received à true dans /data/cycle-state.json. |
| `partner.depth` | À surveiller | La pool AUSD/USDC est trop peu profonde pour convertir | Regarder la pool (prix, liquidité) ; si ça dure, prévenir le partenaire ou ajouter de la liquidité. Ne pas relever la tolérance de 10 bps sans décision. |
| `partner.order_expired` | À surveiller | Un ordre chez le partenaire a expiré sans être exécuté | Runbook, section cycle partenaire. |
| `step.error` | À surveiller | Une étape du keeper a échoué | Lire le détail ; souvent un RPC ou une transaction refusée. |
| `step.exit` | À surveiller | Une étape s'est arrêtée en erreur | Regarder les logs Fly ; la boucle relance au tour suivant. |
| `freeze.dry` | Info | Gel simulé (dry-run) | Rien. |
| `unknown` | À surveiller | Alerte non classée | Lire le détail. |

La table ci-dessus se régénère avec `python3 scripts/alert.py catalog`.

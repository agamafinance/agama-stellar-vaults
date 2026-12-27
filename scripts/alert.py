#!/usr/bin/env python3
"""Telegram alerts for the keeper and the guardian watchdog (docs/ALERTS.md).

    some-step | alert.py tee SOURCE    # echoes every line, sends the ALERT lines of one run of a step
    alert.py info "text"               # a silent information message (start-up)
    alert.py alert "[code] text"       # one alert outside a step (missing secret at start-up)
    alert.py summary STATUS.json       # the daily report, at most once per ALERT_HEARTBEAT_SECS
    alert.py reachable                 # exit code 0 when Telegram would take a message
    alert.py catalog                   # the catalogue as a Markdown table (docs/ALERTS.md)

Every ALERT line carries a code: `ALERT [recon.gap] details`. The catalogue below turns the code into a
message a person can act on: how serious it is, what is happening, what to do. The technical line follows,
for whoever investigates. Three levels:

  URGENT  a person acts now (the vault is frozen, a machine is down, a price is wrong): sound on,
          reminded every hour while it lasts
  WATCH   look at it today (low balance, a stuck transfer, a step that failed): reminded every 6 h
  INFO    nothing to do (start-up, a fall held one round for confirmation): no sound, no reminder

A lasting condition that clears is announced once ("Résolu") after two clean runs in a row, so a missing
reading (an RPC skipped) does not close it. The daily report lists what is still going on. A transient RPC
error (rate limit, timeout) is sent only when it comes back within the hour. When a step fails after it
already sent an alert, its "step exited" line is not sent again; otherwise it comes with the step's last lines.

Env: ALERT_TELEGRAM_TOKEN, ALERT_TELEGRAM_CHAT (both, or nothing is sent), ALERT_PREFIX (default
"Agama testnet"), ALERT_STATE (default /data/alert-state.json), ALERT_HEARTBEAT_SECS (default 86400).
The token never appears in the output, even when Telegram refuses the request.
"""
import json
import os
import re
import sys
import time
import urllib.request

URGENT, WATCH, INFO = "urgent", "watch", "info"
LEVEL = {URGENT: ("🔴", "URGENT"), WATCH: ("🟠", "À surveiller"), INFO: ("ℹ️", "Info")}
REPEAT = {URGENT: 3600, WATCH: 6 * 3600}
CLEAR_RUNS = 2  # clean runs in a row before a condition is announced as resolved
RUNBOOK = "docs/RUNBOOK.md"

# code: (level, title, what it means, what to do, announced when it clears)
CATALOG = {
    # --- the vault or a price is frozen
    "feed.halted": (URGENT, "Le prix du fonds est gelé : le vault est gelé",
                    "Le prix a bougé au-delà de la borne autorisée, ou le guardian l'a arrêté. Valorisations, "
                    "règlements et allocation sont bloqués.",
                    f"Le multisig vérifie la NAV sur Ethereum, enregistre une éventuelle perte, puis force_price "
                    f"et unpause ({RUNBOOK}).", True),
    "feed.empty": (URGENT, "Le prix du fonds n'a jamais été ouvert",
                   "L'oracle n'a aucun prix pour la part du fonds : le vault ne peut rien valoriser.",
                   "Le multisig ouvre le flux avec force_price à la NAV lue sur Ethereum.", True),
    "freeze.done": (URGENT, "Le guardian a gelé le système",
                    "Le watchdog a vu un écart qui dure (prix au-dessus de la NAV, ou Safe et adaptateur en "
                    "désaccord) et a arrêté le prix, l'engine et le vault.",
                    f"Comprendre la cause (détail ci-dessous), puis le multisig relance ({RUNBOOK}).", False),
    "freeze.failed": (URGENT, "Le gel automatique a échoué",
                      "Le guardian a essayé de geler mais la transaction a été refusée.",
                      "Le multisig met en pause à la main (pause du vault et de l'engine, halt du flux).", False),
    "freeze.needed": (URGENT, "Un gel est nécessaire",
                      "Un écart dure et cette machine n'a pas la clé du guardian.",
                      "Vérifier que le watchdog tourne (c'est lui qui gèle), sinon le multisig met en pause.", False),
    "vault.valuation": (URGENT, "Le vault ne sait plus calculer sa valeur",
                        "Une vue du vault échoue : aucune valorisation ne peut être proposée ni réglée.",
                        "Lire le détail (souvent un prix périmé ou gelé) et suivre le runbook.", True),
    # --- money in the wrong place
    "recon.gap": (URGENT, "Le Safe et l'adaptateur ne concordent pas",
                  "L'adaptateur sur Stellar compte plus de parts du fonds que le Safe n'en détient sur Ethereum, "
                  "depuis plusieurs tours. Si ça dure, le guardian gèle tout.",
                  "Vérifier le Safe sur Etherscan et le cycle partenaire (un rachat en cours ?).", True),
    "recon.small": (WATCH, "Petit écart entre le Safe et l'adaptateur",
                    "Un écart de plus de 0,2 %, sous le seuil de gel, qui dure depuis plusieurs tours.",
                    "Comparer les parts du Safe et les unités de l'adaptateur.", True),
    "recon.flight": (WATCH, "Un rachat chez le partenaire dure anormalement",
                     "Des parts ont quitté le Safe pour un rachat il y a plus de 48 h et les USDC ne sont pas "
                     "revenus.", "Regarder l'état du cycle partenaire et l'ordre chez le partenaire.", True),
    "recon.state": (WATCH, "État du cycle partenaire illisible",
                    "Le fichier d'état du cycle est corrompu : un rachat en cours ne serait pas compté.",
                    "Inspecter /data/cycle-state.json sur la machine du keeper.", True),
    "cctp.recipient": (URGENT, "Un transfert CCTP vise une autre adresse que la nôtre",
                       "Un message CCTP vers Ethereum ne crédite pas le Safe d'Agama. Il n'a pas été relayé.",
                       "Vérifier d'où vient ce transfert (adaptateur mal configuré ou tentative).", False),
    "cctp.failed": (WATCH, "Un transfert CCTP n'a pas pu être finalisé",
                    "Des USDC brûlés sur Stellar n'ont pas encore été recréés sur Ethereum.",
                    "Le relais réessaie à chaque tour ; si ça dure, vérifier l'ETH du relayer et l'attestation "
                    "Circle.", True),
    "transit.stuck": (WATCH, "Des USDC sont en transit depuis trop longtemps",
                      "Des USDC envoyés au partenaire n'ont été ni investis ni renvoyés depuis plus de 20 h.",
                      "Regarder le cycle partenaire (ordre en attente ? fenêtre fermée ?).", True),
    "adapter.unbooked": (WATCH, "Des USDC reçus ne sont pas enregistrés",
                         "L'adaptateur a reçu des USDC d'un rachat qui ne sont pas encore comptés.",
                         "L'operator enregistre la réception (runbook).", True),
    "partner.queue_short": (URGENT, "Des rachats attendent des USDC et il n'y a rien à racheter",
                            "Des rachats attendent mais l'adaptateur ne détient plus de parts du fonds.",
                            "Vérifier où est l'argent (en transit ? perte ?) avant toute autre action.", True),
    # --- prices
    "nav.above": (URGENT, "Le prix sur Stellar est au-dessus de la NAV du fonds",
                  "Les sorties paieraient trop. Le watchdog gèle si l'écart dépasse 50 bp ou dure 45 min.",
                  "Vérifier la NAV sur Ethereum et le dernier prix publié (clé du reporter volée ?).", True),
    "nav.below": (WATCH, "Le prix sur Stellar est sous la NAV depuis longtemps",
                  "Le keeper ne publie pas, ou quelqu'un a publié une fausse baisse.",
                  "Vérifier que le keeper tourne et que ses RPC répondent.", True),
    "nav.jump": (WATCH, "La NAV du fonds a fait un saut",
                 "La NAV lue sur Ethereum a beaucoup bougé entre deux lectures.",
                 "Vérifier la NAV chez le partenaire (un RPC qui répond faux ?).", False),
    "nav.stale": (URGENT, "Le partenaire ne publie plus sa NAV",
                  "La dernière NAV hebdomadaire du fonds a plus de 14 jours : le keeper ne relaie plus, et le "
                  "vault gèlera quand le prix sera trop vieux.", "Contacter le partenaire.", True),
    "nav.read": (WATCH, "Lecture de la NAV impossible",
                 "Les RPC Ethereum ne sont pas d'accord (même après une seconde lecture) ou pas assez nombreux : le "
                 "prix n'est pas relayé et aucune valorisation n'est proposée ni réglée ce tour-ci.",
                 "Rien si c'est ponctuel ; si ça dure, le détail dit quel RPC répond autrement : le retirer de "
                 "partner.rpcs (deployments/*.json) ou de WATCH_RPCS.", True),
    "price.age": (URGENT, "Le prix du fonds va bientôt être trop vieux",
                  "Le dernier prix publié approche la limite : au-delà, le vault ne peut plus se valoriser.",
                  "Vérifier que le keeper publie (logs Fly) et que le reporter a des XLM.", True),
    "price.held": (INFO, "Baisse du prix détectée, en attente de confirmation",
                   "Une baisse ou un gros mouvement de la NAV est retenu un tour, pour être relu sur un bloc plus "
                   "récent avant d'être publié.", "Rien.", False),
    "price.move": (WATCH, "Mouvement du prix du fonds publié",
                   "Une baisse ou un gros mouvement, confirmé sur deux tours, vient d'être publié.",
                   "Vérifier que c'est cohérent avec ce que le partenaire annonce.", False),
    "price.source_old": (WATCH, "Prix refusé : source trop vieille",
                         "L'oracle a refusé le prix parce que le bloc Ethereum lu est trop ancien.",
                         "Rien si c'est ponctuel ; sinon vérifier les RPC.", False),
    "confirm.mismatch": (URGENT, "Hausse de prix proposée qui ne correspond pas à la NAV",
                         "Le reporter a proposé une hausse que la NAV du fonds ne justifie pas. Elle n'est pas "
                         "appliquée. Clé du reporter compromise ?",
                         "Vérifier la clé du reporter ; le multisig peut la retirer.", True),
    "confirm.failed": (WATCH, "La confirmation d'un prix a échoué",
                       "Le watchdog n'a pas pu confirmer une hausse ou une baisse ; il réessaie au tour suivant.",
                       "Lire le détail si ça se répète.", False),
    "oracle.reporter": (URGENT, "La clé du keeper n'est plus autorisée à publier",
                        "Le compte reporter n'est pas dans la liste de l'oracle : plus aucun prix ne sera publié.",
                        "Le multisig ajoute le reporter, ou corriger le secret AGV_REPORTER_TOML.", True),
    "watch.blind": (URGENT, "Le watchdog ne voit plus rien",
                    "Depuis 30 min, le watchdog n'arrive plus à rendre de verdict sur le Safe ou sur la NAV (RPC en "
                    "désaccord ou en panne, ordres de rachat illisibles, démarrage sans décimales) : il ne pourrait "
                    "pas geler en cas de problème.",
                    "Lire les WARN du watchdog (fly logs -a agama-guardian-testnet) : remplacer les RPC en cause "
                    "dans WATCH_RPCS, ou vérifier partner.matchingEngine dans le fichier de déploiement.", True),
    "rpc.low": (URGENT, "Presque plus de RPC Ethereum",
                "Il reste juste le minimum de RPC Ethereum qui répondent (ou moins) : un de plus qui tombe et la "
                "NAV n'est plus lue, donc plus de prix relayé ni de règlement.",
                "Remplacer les RPC en panne (liste ci-dessous) dans deployments/*.json partner.rpcs (keeper) ou "
                "WATCH_RPCS (watchdog), puis redéployer.", True),
    "rpc.down": (WATCH, "Des RPC Ethereum ne répondent plus",
                 "Deux RPC ou plus sont en panne, ou un seul depuis plus de 6 h. Le quorum tient encore.",
                 "Remplacer les RPC en panne (liste ci-dessous) dans deployments/*.json partner.rpcs (keeper) ou "
                 "WATCH_RPCS (watchdog).", True),
    "rpc.chain": (WATCH, "Un RPC Ethereum répond pour la mauvaise chaîne",
                  "Il est écarté, mais il faut le retirer de la configuration.",
                  "Retirer ce RPC de PARTNER_RPCS ou WATCH_RPCS.", False),
    "bond.halted": (URGENT, "Le prix de l'obligation Etherfuse est gelé",
                    "Le flux de l'obligation est arrêté : le vault est gelé.",
                    "Le multisig vérifie le prix Etherfuse puis force_price.", True),
    "bond.sources": (WATCH, "Les sources de prix Etherfuse ne sont pas d'accord",
                     "Le prix de l'obligation n'est pas publié.", "Rien si c'est ponctuel.", True),
    "bond.stale": (WATCH, "Les sources de prix Etherfuse sont trop vieilles",
                   "Le prix de l'obligation n'est pas publié.", "Rien si c'est ponctuel.", True),
    "bond.late": (URGENT, "Le prix de l'obligation Etherfuse n'est plus publié",
                  "Au bout de 72 h, l'adaptateur le refuse : plus aucun règlement n'est possible et l'app l'affiche.",
                  "Vérifier l'app Fly agama-price-mainnet, ou lancer scripts/bond_price.py à la main.", True),
    "bond.gap": (URGENT, "Le prix de l'obligation sur Stellar n'est pas celui d'Etherfuse",
                 "Plus rien n'est réglé tant que l'écart dure : soit le prix n'est plus publié, soit il a été falsifié.",
                 "Vérifier l'app Fly agama-price-mainnet. Si son prix est faux, sa clé est compromise : le multisig la retire.",
                 True),
    "bond.config": (WATCH, "Le flux de l'obligation attend une confirmation",
                    "Il devrait être en mode « confiance », sans confirmation.",
                    "Le multisig règle set_guard avec confirm à false.", True),
    # --- liveness and configuration
    "keeper.down": (URGENT, "Le keeper semble arrêté",
                    "Aucun prix publié depuis plus de 3 h : le keeper ne tourne plus ou ne peut plus publier.",
                    "fly status puis fly logs sur l'app du keeper ; redémarrer la machine.", True),
    "machine.down": (URGENT, "Une machine mainnet est arrêtée ou bloquée",
                     "Elle ne répond plus, ou ne termine plus ses tours : ce qu'elle fait d'habitude ne se fait plus.",
                     "fly status puis fly logs sur l'app nommée dans le détail ; redémarrer la machine.", True),
    "app.down": (WATCH, "L'app ne répond plus", "La page du vault ne s'ouvre pas, vue depuis nos serveurs.",
                 "Ouvrir https://app.agama.finance/stellar ; si elle est cassée, regarder le dernier déploiement Vercel.", True),
    "share.moved": (URGENT, "Le prix de l'agUSD a fait un saut",
                    "Il a bougé de plus de 0,5 % entre deux tours, bien plus qu'un rendement normal.",
                    "Regarder le dernier règlement et le prix des obligations. Si rien ne l'explique, le multisig met en "
                    "pause.", False),
    "key.used": (URGENT, "Une clé qui ne doit pas servir a signé",
                 "Le multisig, le guardian, le curator ou l'operator a envoyé une transaction. Le système automatique ne "
                 "les utilise pas.",
                 "Si personne de l'équipe ne l'a fait, la clé est compromise : pause par le multisig, puis changer la clé.",
                 False),
    "ttl.low": (URGENT, "Un contrat va bientôt expirer sur Stellar",
                "Passé ce délai il est archivé et ne répond plus tant qu'il n'est pas restauré. Le keeper aurait dû le "
                "prolonger.", "Le prolonger à la main (stellar contract extend), puis lire les logs du keeper.", True),
    "config.secret": (URGENT, "Un secret manque : la machine ne tourne pas",
                      "Une clé attendue n'est pas configurée sur Fly.",
                      "fly secrets set sur l'application concernée, puis redémarrer.", False),
    "config.deployment": (URGENT, "Fichier de déploiement incomplet",
                          "Le fichier de déploiement ne décrit pas le Safe.",
                          "Corriger deployments/*.json et redéployer la machine.", False),
    "xlm.low": (WATCH, "Un compte de service manque de XLM",
                "Sans XLM, ce compte ne pourra plus payer ses transactions : prix, valorisations, règlements ou "
                "placements s'arrêtent.",
                "Envoyer des XLM au compte nommé dans le détail.", True),
    "adapter.unknown": (URGENT, "Un placement inconnu est branché sur le vault",
                        "Un adaptateur est enregistré on-chain mais absent du fichier de déploiement.",
                        "Si l'ajout est voulu, compléter deployments/*.json et redéployer les machines. Sinon, mettre en "
                        "pause et le retirer avec le multisig.", True),
    "adapter.cap": (WATCH, "La répartition visée dépasse un plafond",
                    "La part visée pour un placement est au-dessus de son plafond on-chain : le surplus reste en caisse.",
                    "Baisser la part dans deployments/*.json, ou relever le plafond avec le multisig.", True),
    "network.rent": (WATCH, "Le stockage devient cher sur Stellar",
                     "L'état du réseau approche de sa taille cible. Au-delà, le loyer payé à chaque écriture est "
                     "multiplié par des centaines, pour nous comme pour les déposants.",
                     "Recharger les comptes de service en XLM et suivre le vote des validateurs sur la cible.", True),
    "ttl.failed": (WATCH, "La prolongation d'un contrat a échoué",
                   "Les contrats Soroban doivent être prolongés régulièrement ; une tentative a échoué.",
                   "Réessaie demain ; si ça se répète, prolonger à la main (stellar contract extend).", False),
    "loss.budget": (WATCH, "Le budget de pertes est presque épuisé",
                    "Les achats et ventes du fonds ont utilisé plus de 80 % de la marge de pertes autorisée sur la fenêtre en cours. "
                    "Au-delà, les opérations sont refusées.",
                    "Vérifier les derniers achats et ventes (prix, slippage).", True),
    # --- epochs: valuation, settlement, claims
    "valuation.pending": (URGENT, "Une valorisation proposée n'est pas réglée",
                          "Le keeper a proposé une valorisation et le watchdog ne l'a pas réglée dans le délai prévu. "
                          "Les demandes figées ne sont ni servies ni annulables, et rien n'est investi en attendant.",
                          "Lire les alertes du watchdog (règlement refusé, écart de valorisation) et vérifier qu'il "
                          f"tourne ; sinon le multisig règle lui-même ({RUNBOOK}, section 7).", True),
    "valuation.mismatch": (URGENT, "La valorisation proposée ne correspond pas à celle du watchdog",
                           "Le watchdog a recalculé la valeur du vault avec la NAV publiée par le partenaire et trouve "
                           "un autre chiffre. Il ne règle pas. Si le partenaire vient de publier une NAV, le keeper "
                           "repropose tout seul en 15 à 30 min ; sinon, clé du keeper compromise ?",
                           "Si ça dure plus de 30 min : comparer les deux chiffres du détail avec la NAV sur Ethereum. Si la proposition est "
                           f"fausse, changer la clé du keeper ; si elle est juste, le multisig règle ({RUNBOOK}, "
                           "section 7).", True),
    "valuation.replaced": (WATCH, "Une valorisation est reproposée sans cesse",
                           "Le keeper remplace sa proposition quand la NAV change avant le règlement. Il l'a fait plus de "
                           "3 fois sans qu'aucune ne soit réglée.",
                           "Regarder pourquoi le watchdog ne règle pas (ses alertes, ses logs) et si la NAV du "
                           "partenaire bouge vraiment aussi souvent.", True),
    "valuation.gap": (URGENT, "Valorisation refusée : trop loin de la valeur calculée par le vault",
                      "La valeur à la NAV publiée par le partenaire s'écarte de la valeur calculée par le vault au prix "
                      "de l'oracle de plus que la borne max_nav_gap_bps. Aucun règlement n'est possible tant que "
                      "l'écart dure.",
                      "Vérifier la NAV sur Ethereum et le prix sur Stellar. Une forte hausse se résorbe en 7 jours "
                      "(lissage de l'oracle) ; si la NAV est juste, le multisig peut relever la borne avec "
                      "set_max_nav_gap_bps.", True),
    "valuation.refused": (URGENT, "Valorisation refusée par le vault",
                          "Le vault a refusé la proposition du keeper pour une autre raison que l'écart avec sa propre "
                          "valeur : variation du prix de la part hors des garde-fous, vault en pause, clé non "
                          "autorisée.",
                          "Lire le code d'erreur du détail. Si la variation est réelle (perte de crédit), le multisig "
                          "propose avec owner_propose_valuation.", True),
    "valuation.held": (WATCH, "Une valorisation est due mais retenue",
                       "Le keeper ne propose que dans un tour où la NAV du fonds et le Safe ont été vérifiés, et une "
                       "fois la valorisation précédente expirée. Depuis plus d'une heure, aucun tour n'a pu le faire.",
                       "Lire la raison dans le détail (NAV en confirmation, RPC en désaccord, écart Safe/adaptateur, "
                       "valorisation encore valide que le watchdog doit expirer).", True),
    "settle.failed": (WATCH, "Le règlement d'une valorisation n'a pas eu lieu",
                      "Le watchdog n'a pas pu vérifier la valorisation proposée (pas assez de RPC d'accord, Safe non "
                      "vérifié, clé du settler absente) ou la transaction a été refusée. Il réessaie au tour suivant.",
                      "Rien si c'est ponctuel ; sinon lire la raison dans le détail : RPC de WATCH_RPCS, secret "
                      "SETTLER_KEY, XLM du compte settler.", True),
    "settle.sign": (URGENT, "Un règlement attend vos signatures",
                    "Le watchdog a recalculé la valeur du vault et trouve la même que le keeper. La transaction de "
                    "règlement est prête, dans le fichier joint. Tant qu'elle n'est pas signée, les demandes sont gelées "
                    "et rien n'est investi.",
                    "Chaque signataire, sur son ordinateur : python3 scripts/settle_ms.py sign <fichier> --deployment "
                    "<déploiement> --ledger, puis passe le fichier signé au suivant ; le dernier ajoute --send. L'outil "
                    f"refuse un fichier qui ferait autre chose ({RUNBOOK}, section 6).", True),
    "settle.dont_sign": (URGENT, "NE PAS SIGNER le règlement en attente",
                         "Depuis l'envoi du fichier, le watchdog ne confirme plus la valeur proposée.",
                         "Ne rien signer ni envoyer. Lire la raison dans le détail, puis attendre un nouveau fichier.",
                         True),
    "redeem.waiting": (WATCH, "Des rachats attendent des USDC depuis plusieurs jours",
                       "Les USDC disponibles ne couvrent pas les demandes de rachat, et la plus ancienne attend depuis "
                       "plus longtemps que le délai prévu (REDEEM_WAIT_DAYS).",
                       "Vérifier que le rachat chez le partenaire est parti (cycle partenaire, plafond du jour, "
                       "fenêtre du partenaire).", True),
    "claim.failed": (WATCH, "Des versements aux déposants échouent",
                     "Le keeper n'arrive pas à remettre des agUSD ou des USDC réglés à leur destinataire. L'argent reste "
                     "réservé pour lui dans le vault ; les autres versements continuent.",
                     "Lire le détail : souvent un compte sans trustline USDC, à prévenir. Il peut réclamer lui-même "
                     "plus tard.", True),
    # --- the closed mainnet launch (scripts/monitor.py)
    "closed.changed": (URGENT, "Un réglage du système mainnet a changé",
                       "Un propriétaire, un rôle, un signataire ou le code d'un contrat n'est plus celui du déploiement.",
                       "Si personne de l'équipe ne l'a fait, une clé est compromise : pause par le multisig, puis changer "
                       "les clés.", True),
    "closed.open": (URGENT, "Le plafond des dépôts a changé",
                    "Le plafond du vault n'est plus celui que l'équipe a fixé.",
                    "Si personne de l'équipe ne l'a fait, le multisig remet set_max_cap à la valeur prévue.", True),
    "closed.deposit": (WATCH, "Un dépôt attend sur mainnet",
                       "Il attend depuis plus d'une heure : le règlement automatique ne passe pas.",
                       "Vérifier les apps Fly agama-keeper-mainnet et agama-settler-mainnet.", True),
    "closed.short": (URGENT, "Le vault détient moins que sa valeur",
                     "Ses USDC et ses obligations Etherfuse doivent faire toute sa valeur.",
                     "Le multisig met en pause, puis chercher la transaction qui a sorti les USDC.", True),
    "closed.paused": (WATCH, "Un contrat mainnet est en pause", "Le multisig ou le guardian l'a arrêté.",
                      "Vérifier que c'est voulu ; sinon le multisig relance avec unpause.", True),
    "closed.request": (WATCH, "Un retrait attend sur mainnet",
                       "Il attend depuis plus d'une heure : pas assez d'USDC libres, ou le règlement automatique ne passe pas.",
                       "Vérifier les USDC libres du vault, puis les apps Fly agama-keeper-mainnet et agama-settler-mainnet.",
                       True),
    "health.error": (WATCH, "Un contrôle de santé a échoué",
                     "Le keeper n'a pas pu lire un indicateur.", "Lire le détail ; souvent un RPC.", False),
    # --- the partner cycle
    "partner.allowance": (WATCH, "Plafond journalier du Safe atteint",
                          "Les règles du Safe (Zodiac Roles) limitent les montants par jour. Le cycle reprend quand "
                          "le plafond se recharge (24 h). Normal les jours de gros tests sur testnet.",
                          "Rien, sauf si des rachats attendent.", False),
    "partner.subscribe": (WATCH, "L'achat de parts chez le partenaire a échoué",
                          "Les USDC restent en transit ; le cycle réessaie au tour suivant.",
                          "Lire le détail si ça se répète.", True),
    "partner.redeem": (WATCH, "Le rachat chez le partenaire a échoué",
                       "Les rachats attendent plus longtemps ; le cycle réessaie au tour suivant.",
                       "Lire le détail si ça se répète.", True),
    "partner.preflight": (WATCH, "Le partenaire n'est pas utilisable",
                          "Contrats du partenaire en pause, ou compte non autorisé : rien n'est envoyé.",
                          "Lire le détail ; contacter le partenaire si ça dure.", True),
    "partner.booking": (URGENT, "Impossible de savoir si une écriture sur Stellar est déjà passée",
                        "Le cycle partenaire a envoyé confirm_subscription ou receive_redemption sans en voir le "
                        "résultat, et ne peut pas relire les événements de l'adaptateur. Il ne renvoie rien tant "
                        "que ce n'est pas tranché : un second envoi compterait les parts deux fois.",
                        "Lire les événements de l'adaptateur (stellar.expert) depuis le ledger indiqué ; si "
                        "l'écriture est passée, mettre confirmed/received à true dans /data/cycle-state.json.",
                        True),
    "partner.depth": (WATCH, "La pool AUSD/USDC est trop peu profonde pour convertir",
                      "Même 100 USDC (ou AUSD) perdraient plus de 0,1 % dans la pool Uniswap : la politique du Safe "
                      "refuserait la conversion. Rien n'est envoyé ; le keeper réessaie à chaque tour, et convertit "
                      "par morceaux dès que la pool le permet. Les USDC attendent dans le Safe (souscription) ou les "
                      "AUSD (sortie).",
                      "Regarder la pool (prix, liquidité) ; si ça dure, prévenir le partenaire ou ajouter de la "
                      "liquidité. Ne pas relever la tolérance de 10 bps sans décision.", True),
    "partner.order_expired": (WATCH, "Un ordre chez le partenaire a expiré sans être exécuté",
                              "Il faut l'annuler et le retirer de l'état du cycle.",
                              "Runbook, section cycle partenaire.", False),
    # --- the loop itself
    "step.error": (WATCH, "Une étape du keeper a échoué",
                   "Une étape a levé une erreur ; les autres étapes ont continué.",
                   "Lire le détail ; souvent un RPC ou une transaction refusée.", False),
    "step.exit": (WATCH, "Une étape s'est arrêtée en erreur",
                  "Le programme d'une étape s'est arrêté avant la fin. Ses dernières lignes sont ci-dessous.",
                  "Regarder les logs Fly ; la boucle relance au tour suivant.", False),
    "freeze.dry": (INFO, "Gel simulé (dry-run)", "Le guardian aurait gelé.", "Rien.", False),
    "unknown": (WATCH, "Alerte non classée", "Une alerte sans code connu (à ajouter au catalogue).",
                "Lire le détail.", False),
}

TRANSIENT = re.compile(r"retry later|queue full|timed? ?out|rate limit|(?<![\d.,])(?:429|50[234])(?![\d.,])|"
                       r"temporarily|connection reset|block not found", re.I)
SIGN_FILE = re.compile(r"settle-[0-9a-f]{8}\.xdr")
PENDING_SECS = 3600  # a transient alert seen again within this window is real
ALERT_LINE = re.compile(r"(?:^|\s)ALERT\s+(.*)")
CODED = re.compile(r"^\[([a-z_.]+)\]\s*(.*)$", re.S)
# Paid RPC providers carry their API key in the URL (path, query or user info): an error quoting a URL keeps only
# its scheme and host, in the logs and in Telegram.
URL = re.compile(r"\b(https?|wss?)://(?:[^/\s@]+@)?([A-Za-z0-9.-]+)(?::\d+)?([^\s'\"<>)\]]*)")


def redact(text):
    return URL.sub(lambda m: f"{m.group(1)}://{m.group(2)}" + ("/…" if m.group(3) not in ("", "/") else ""), text)


def env(k, default=""):
    return os.environ.get(k, default)


def state_path():
    return env("ALERT_STATE", "/data/alert-state.json")


def load():
    try:
        with open(state_path()) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def save(s):
    try:
        tmp = state_path() + ".tmp"
        with open(tmp, "w") as f:
            json.dump(s, f)
        os.replace(tmp, state_path())
    except OSError as e:  # a full disk must not break the pipe of the step being logged
        print(f"WARN  alert state not saved: {type(e).__name__}", flush=True)


def post(text, silent=False):
    token, chat = env("ALERT_TELEGRAM_TOKEN"), env("ALERT_TELEGRAM_CHAT")
    if not token or not chat:
        return False
    body = json.dumps({"chat_id": chat, "text": text[:4000], "disable_web_page_preview": True,
                       "disable_notification": silent}).encode()
    req = urllib.request.Request(f"https://api.telegram.org/bot{token}/sendMessage", body,
                                 {"Content-Type": "application/json"})
    for wait in (2, 5, None):  # a one-off alert that is not sent now is never sent
        try:
            urllib.request.urlopen(req, timeout=10).read()
            return True
        except Exception as e:  # the sink failing must never stop the keeper
            code = getattr(e, "code", "")
            print(f"WARN  telegram send failed: {type(e).__name__} {code}".rstrip(), flush=True)
            if wait is None or code in (400, 401, 403, 404):  # refused: asking again changes nothing
                return False
            time.sleep(wait)


def reachable():
    """Whether Telegram takes our token and still knows the chat, without sending anything."""
    token, chat = env("ALERT_TELEGRAM_TOKEN"), env("ALERT_TELEGRAM_CHAT")
    try:
        with urllib.request.urlopen(f"https://api.telegram.org/bot{token}/getChat?chat_id={chat}", timeout=10) as r:
            return bool(token and chat and json.load(r).get("ok"))
    except Exception as e:
        print(f"WARN  telegram not reachable: {type(e).__name__} {getattr(e, 'code', '')}".rstrip(), flush=True)
        return False


def post_file(path, caption):
    """The file beside a message (a transaction to sign): Telegram cuts messages at 4096 characters."""
    token, chat = env("ALERT_TELEGRAM_TOKEN"), env("ALERT_TELEGRAM_CHAT")
    if not token or not chat:
        return False
    name, line = os.path.basename(path), "agama" + os.urandom(12).hex()
    try:
        with open(path) as f:
            content = f.read()
        part = f"--{line}\r\nContent-Disposition: form-data; name="
        body = (f'{part}"chat_id"\r\n\r\n{chat}\r\n{part}"caption"\r\n\r\n{caption}\r\n'
                f'{part}"document"; filename="{name}"\r\nContent-Type: text/plain\r\n\r\n{content}\r\n--{line}--\r\n')
        urllib.request.urlopen(urllib.request.Request(
            f"https://api.telegram.org/bot{token}/sendDocument", body.encode(),
            {"Content-Type": f"multipart/form-data; boundary={line}"}), timeout=20).read()
        return True
    except Exception as e:
        print(f"WARN  telegram file failed: {type(e).__name__} {getattr(e, 'code', '')}".rstrip(), flush=True)
        return False


def prefix():
    return env("ALERT_PREFIX", "Agama testnet")


def parse(msg):
    """`[code] details` -> (code, details); a line without a known code is `unknown`."""
    m = CODED.match(msg.strip())
    if m and m.group(1) in CATALOG:
        return m.group(1), m.group(2).strip()
    return "unknown", msg.strip()


def duration(secs):
    secs = int(secs)
    if secs < 3600:
        return f"{max(secs // 60, 1)} min"
    if secs < 86400:
        return f"{secs // 3600} h {secs % 3600 // 60:02d}"
    return f"{secs // 86400} j {secs % 86400 // 3600} h"


def render(code, detail, since=None, now=None):
    level, title, what, todo, _ = CATALOG[code]
    icon, word = LEVEL[level]
    head = f"{icon} {word} · {prefix()}\n{title}"
    if since is not None and now is not None and now - since >= 60:
        head += f" (depuis {duration(now - since)})"
    body = [head, "", what]
    if todo and todo != "Rien.":
        body += ["", f"À faire : {todo}"]
    if detail:
        body += ["", f"Détail : {detail[:1200]}"]
    return "\n".join(body)


def key(code, detail):
    """One key per code; `unknown` alerts are told apart by their text without the numbers,
    settlements to sign by their file: a new one must not pass for a reminder of the last."""
    m = SIGN_FILE.match(detail) if code in ("settle.sign", "settle.dont_sign") else None
    if m:
        return f"{code}:{m.group(0)}"
    if code in ("closed.changed", "machine.down", "key.used"):  # one per thing changed: a second change must not pass for a reminder of the first
        return f"{code}:{detail.split(': ')[0]}"
    return code if code != "unknown" else "unknown:" + re.sub(r"\d+([.,]\d+)*", "#", detail)[:120]


def sign_path(detail):
    """Where the watchdog wrote the transaction named by a settle.sign alert: beside the alerts' own state."""
    m = SIGN_FILE.match(detail)
    return os.path.join(os.path.dirname(state_path()), m.group(0) if m else "settle-unknown.xdr")


def alert(msg, now=None, s=None, source="-"):
    """Decides and sends one alert; returns what happened (for tests and logs)."""
    now = now or time.time()
    own = s is None
    s = load() if own else s
    sent, pending, active = s.setdefault("sent", {}), s.setdefault("pending", {}), s.setdefault("active", {})
    code, detail = parse(msg)
    level, _, _, _, lasting = CATALOG[code]
    k = key(code, detail)
    act = active.setdefault(source, {})
    since = act[k]["since"] if k in act else now
    if level == INFO:
        result = "sent" if post(render(code, detail), silent=True) else "unsent"
    elif k in sent and now - sent[k] < REPEAT[level]:
        result = "repeat"
    elif level != URGENT and TRANSIENT.search(detail) and (k not in pending or now - pending[k] > PENDING_SECS):
        pending[k] = now
        result = "pending"
    elif (code != "settle.sign" or post_file(sign_path(detail), "À signer")) \
            and post(render(code, detail, since if k in act else None, now)):
        pending.pop(k, None)
        sent[k] = now
        result = "sent"
    else:
        result = "unsent"  # not marked sent: the next occurrence tries again
    if result in ("sent", "repeat") and lasting:
        act[k] = {"since": since, "code": code, "miss": 0}
    for d in (sent, pending):  # forget what is older than two days
        for old in [x for x, t in d.items() if now - t > 2 * 86400]:
            del d[old]
    if own:
        save(s)
    return result


def resolve(source, seen, now=None, s=None):
    """After a clean run of `source`: a lasting condition missing from CLEAR_RUNS runs in a row is over."""
    now = now or time.time()
    own = s is None
    s = load() if own else s
    act = s.setdefault("active", {}).setdefault(source, {})
    done = []
    for k in list(act):
        if k in seen:
            act[k]["miss"] = 0
            continue
        act[k]["miss"] = act[k].get("miss", 0) + 1
        if act[k]["miss"] < CLEAR_RUNS:
            continue
        title = CATALOG[act[k]["code"]][1]
        if post(f"✅ Résolu · {prefix()}\n{title}\n(a duré {duration(now - act[k]['since'])})", silent=True):
            done.append(k)
            del act[k]
            s.setdefault("sent", {}).pop(k, None)
    if own:
        save(s)
    return done


def tee(source):
    """Never raises while reading: the step piping into it must not get a broken pipe."""
    s = load()
    seen, sent_any, held, crashed, unverified = set(), False, False, False, False
    tail = []
    for line in sys.stdin:
        line = redact(line)
        sys.stdout.write(line)
        sys.stdout.flush()
        m = ALERT_LINE.search(line)
        if not m:
            if line.strip():
                tail = (tail + [line.strip()[-200:]])[-5:]
            continue
        code, detail = parse(m.group(1))
        if code in ("step.exit", "step.error", "health.error"):
            crashed = True
        if code == "settle.failed":  # nothing was verified: that does not close a request for signatures
            unverified = True
        msg = m.group(1)
        if code == "step.exit":
            if held or sent_any:
                continue  # the step's own alert already says what went wrong
            msg = f"[step.exit] {detail}" + ("\n" + "\n".join(tail) if tail else "")
        k = key(code, detail)
        if k in seen:
            continue  # the same condition reported twice in one run (by two checks)
        seen.add(k)
        try:
            r = alert(msg, s=s, source=source)
            held = r == "pending"
            sent_any = sent_any or r in ("sent", "repeat")
        except Exception as e:
            print(f"WARN  alert not processed: {type(e).__name__}", flush=True)
    if not crashed:  # a run cut short says nothing about the conditions it did not reach
        if unverified:
            seen |= {k for k in s.get("active", {}).get(source, {}) if k.startswith("settle.")}
        try:
            resolve(source, seen, s=s)
        except Exception as e:
            print(f"WARN  resolve not processed: {type(e).__name__}", flush=True)
    save(s)


def fnum(x, d=2):
    return f"{x:,.{d}f}".replace(",", " ")


def summary(path, now=None):
    """The daily report: the keeper's key figures and what is still going on."""
    now = now or time.time()
    s = load()
    if now - s.get("heartbeat", 0) < int(env("ALERT_HEARTBEAT_SECS", "86400")):
        return "skipped"
    try:
        with open(path) as f:
            st = json.load(f)
    except (OSError, ValueError):
        st = {}
    lines = []
    if st.get("total") is not None:
        line = f"Valeur du vault : {fnum(st['total'])} USDC"
        if st.get("liquid") is not None:
            line += f" (dont {fnum(st['liquid'])} en caisse)"
        lines.append(line)
        if st.get("supply"):
            lines.append(f"Prix de l'agUSD : {st['total'] / st['supply']:.6f} USDC")
    if st.get("price") is not None:
        lines.append(f"Prix de la part du fonds : {st['price']:.7f}, publié il y a {duration(st.get('price_age', 0))}")
    if st.get("adapter_units") is not None:
        gap = st["adapter_units"] - st.get("in_flight", 0) - st.get("safe_shares", 0)
        lines.append(f"Safe {fnum(st.get('safe_shares', 0), 6)} parts, adaptateur {fnum(st['adapter_units'], 6)} "
                     f"unités : {'concordent' if abs(gap) <= 1e-6 else f'écart de {fnum(gap, 6)}'}")
    if st.get("pending_deposits") is not None:
        lines.append(f"Demandes en attente : {fnum(st['pending_deposits'])} USDC de dépôts, "
                     f"{fnum(st.get('queue_shares', 0))} agUSD de rachats")
    if st.get("xlm"):
        role, bal = min(st["xlm"].items(), key=lambda x: x[1])
        lines.append(f"XLM le plus bas : {fnum(bal)} ({role})")
    if not st:
        lines.append("Chiffres indisponibles : le keeper n'a pas encore écrit son état.")
    elif st.get("time") and now - st["time"] > 3 * 3600:
        lines.append(f"Attention : chiffres vieux de {duration(now - st['time'])}.")
    active = [v for a in s.get("active", {}).values() for v in a.values()]
    if active:
        head = f"🟠 Rapport quotidien · {prefix()}\n{len(active)} problème(s) en cours :"
        lines = [f"• {CATALOG[v['code']][1]} (depuis {duration(now - v['since'])})" for v in active] + [""] + lines
    else:
        head = f"✅ Rapport quotidien · {prefix()}\nAucun problème en cours."
    if post(head + "\n\n" + "\n".join(lines), silent=True):
        s["heartbeat"] = now
        save(s)
        return "sent"
    return "unsent"


def catalog_md():
    rows = ["| Code | Niveau | Message | À faire |", "| --- | --- | --- | --- |"]
    for code, (level, title, _, todo, _) in CATALOG.items():
        rows.append(f"| `{code}` | {LEVEL[level][1]} | {title} | {todo} |")
    return "\n".join(rows)


def main():
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "tee":
        tee(sys.argv[2] if len(sys.argv) > 2 else "-")
    elif cmd == "info" and len(sys.argv) > 2:
        post(f"ℹ️ {prefix()}\n{sys.argv[2]}", silent=True)
    elif cmd == "alert" and len(sys.argv) > 2:
        print(alert(sys.argv[2], source="startup"))
    elif cmd == "summary" and len(sys.argv) > 2:
        print(summary(sys.argv[2]))
    elif cmd == "reachable":
        sys.exit(0 if reachable() else 1)
    elif cmd == "catalog":
        print(catalog_md())
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()

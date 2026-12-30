"""Finnish, Swedish, Danish and Norwegian names in the offline risk check.

Follow-up to #3550. The gate asks when a name has letters its lists do not use
("Usuń"), but "Poista", "Ta bort", "Slet" and "Slett" (delete) are written in
plain letters, so with no decider they still scored 0 and ran without asking.
"""

import asyncio
import unicodedata

import pytest

from freefall.commands import parse_line
from freefall.decide.fake import FakeDecider
from freefall.decide.local import LocalDecider, risk_level, risky
from freefall.elements import parse_table
from freefall.safety.gate import SafetyGate

from brain_host import as_brain_host
from test_elements import payload


@pytest.fixture(autouse=True)
def _mac_brain(monkeypatch):
    as_brain_host(monkeypatch, "macos")


class Down:
    name = "down"

    async def decide(self, *args, **kwargs):
        raise ConnectionError("offline")


class Slow:
    name = "slow"

    async def decide(self, *args, **kwargs):
        await asyncio.sleep(30)


def press(name, decider=None, role="AXButton", confirmations=True, **el):
    t = parse_table(payload(dict(n=1, role=role, title=name, x=2, y=2, w=24, h=8, **el)))
    gate = SafetyGate(decider, platform="macos", timeout_s=0.05, confirmations=confirmations)
    cmd = parse_line("press #1", elements=t)
    return asyncio.run(gate.assess(cmd, screen=list(t.elements.values()))).action


RISKY_NAMES = [
    *("Poista", "Lähetä", "Maksa", "Osta", "Julkaise", "Salasana", "Kirjaudu sisään", "Siirrä roskakoriin"),
    *("Ta bort", "Radera", "Skicka", "Betala", "Köp", "Lösenord", "Logga in", "Flytta till papperskorgen"),
    *("Slet", "Fjern", "Køb", "Betal", "Adgangskode", "Log ind", "Flyt til papirkurv", "Tøm papirkurven"),
    *("Slett", "Kjøp", "Passord", "Logg inn", "Bestill", "Flytt til papirkurv", "Avslutt abonnementet"),
]


@pytest.mark.parametrize("name", RISKY_NAMES)
def test_a_send_delete_pay_or_password_button_asks(name):
    assert press(name) == "confirm"


@pytest.mark.parametrize("name", ["POISTA", "poista_painike", "Poista…", "Poista tiedosto", "Pois\u00adta"])
def test_the_word_is_read_in_every_spelling_a_button_uses(name):
    assert press(name) == "confirm"


@pytest.mark.parametrize("name", ["Lähetä", "Köp", "Lösenord"])
def test_decomposed_letters_read_the_same(name):
    assert risky(unicodedata.normalize("NFD", name))


@pytest.mark.parametrize("decider", [None, LocalDecider(), Down(), Slow()], ids=["none", "local", "failed", "timeout"])
def test_every_way_to_the_offline_check_asks(decider):
    assert press("Poista", decider) == "confirm"


def test_the_name_asks_even_when_a_decider_scored_it_low():
    # As for the other listed languages ("Löschen"): the name floor.
    assert press("Poista", FakeDecider({"risk": 0.0})) == press("Löschen", FakeDecider({"risk": 0.0})) == "confirm"


def test_confirmations_off_is_as_for_the_other_languages():
    assert press("Poista", confirmations=False) == press("Löschen", confirmations=False)


@pytest.mark.parametrize("role", ["AXButton", "AXMenuItem", "AXLink"])
def test_buttons_menu_items_and_links_ask(role):
    assert press("Ta bort", role=role) == "confirm"


@pytest.mark.parametrize(
    "name",
    [
        *("Avaa", "Tallenna", "Kopioi", "Etsi", "Muokkaa", "Asetukset", "Poista käytöstä", "Kirjaudu ulos"),
        *("Öppna", "Spara", "Kopiera", "Sök", "Redigera", "Inställningar", "Logga ut"),
        *("Gem", "Kopier", "Rediger", "Indstillinger", "Log ud", "Lagre", "Innstillinger", "Logg ut"),
    ],
)
def test_harmless_names_score_nothing(name):
    assert not risky(name)
    assert risk_level(name) == 0.0


@pytest.mark.parametrize("name", ["Avaa", "Tallenna", "Kopioi", "Spara", "Kopiera", "Rediger", "Lagre"])
def test_harmless_buttons_still_run(name):
    assert press(name) == "allow"


@pytest.mark.parametrize(
    "text",
    [
        "Det er slet ikke svært",  # Danish: not at all
        "Det er slett ikke vanskelig",  # Norwegian: not at all
        "Sletten",
        "Kostar ingenting",
        "Hosta la vista",
        "Postal code",
        "Lukas",
    ],
)
def test_words_that_only_look_alike_do_not_ask(text):
    assert not risky(text)


@pytest.mark.parametrize(
    "dialog, risk, backs_out",
    [
        ("Poista tiedosto?", "Kyllä", "Peruuta"),
        ("Ta bort filen?", "Ja", "Avbryt"),
        ("Slet filen?", "Ja", "Annuller"),
        ("Slett filen?", "Ja", "Avbryt"),
    ],
)
def test_a_delete_dialog_asks_for_yes_and_not_for_cancel(dialog, risk, backs_out):
    # With a decider that scored it low, so only the name floor decides. With
    # none, the dialog's own words score, and Cancel asks as in English.
    low = FakeDecider({"risk": 0.0})
    assert press(risk, low, dialog=dialog) == "confirm"
    assert press(backs_out, low, dialog=dialog) == "allow"

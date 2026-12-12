"""Exercise keyboard input, the calculator keypad and recovery after an error."""

from science_calc.main import ScienceCalc

from pytui_checks import run_carpet, visible_text


async def calculate(expect):
    app = ScienceCalc()
    async with app.run_test(size=(88, 36)) as pilot:
        await pilot.press(*"2+3*4", "enter")
        expect(visible_text(app, "#result"), "14", "operator precedence")

        await pilot.click("#btn-clear")
        await pilot.press(*"1/0", "enter")
        expect(visible_text(app, "#result"), "Error: division by zero", "invalid calculation")

        await pilot.click("#btn-clear")
        expect(app.query_one("#input").value, "", "clear the expression")
        expect(visible_text(app, "#result"), "0", "clear the error")
        await pilot.press(*"2^5")
        await pilot.click("#btn-calculate")
        expect(visible_text(app, "#result"), "32", "power after recovery")


if __name__ == "__main__":
    run_carpet("SCIENCE_CALC", calculate)

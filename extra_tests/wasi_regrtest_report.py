"""Run regrtest and report whether a case or subtest actually executed."""

from test.libregrtest import testresult


class ReportingResult(testresult.RegressionTestResult):
    executed = False

    def addSuccess(self, test):
        ReportingResult.executed = True
        super().addSuccess(test)

    def addExpectedFailure(self, test, err):
        ReportingResult.executed = True
        super().addExpectedFailure(test, err)

    def addSubTest(self, test, subtest, err):
        if err is None:
            ReportingResult.executed = True
        super().addSubTest(test, subtest, err)


def main():
    # Keep regrtest's execution, failures and skip handling unchanged. The XML
    # report omits empty skip reasons, and the total includes skip-only cases.
    testresult.RegressionTestResult = ReportingResult
    from test.libregrtest.main import main as run_regrtest

    try:
        run_regrtest(_add_python_opts=True)
    finally:
        print(f"WASI_LIB_TEST_EXECUTED={int(ReportingResult.executed)}", flush=True)


if __name__ == "__main__":
    main()

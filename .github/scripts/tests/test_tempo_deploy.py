"""Recovery must retry source verification, never broadcast another contract."""

import pathlib
import re
import subprocess
import unittest


SCRIPT = pathlib.Path(__file__).parents[1] / "tempo-deploy.sh"


class TempoVerifierRecoveryTests(unittest.TestCase):
    def run_recovery(self, scenario):
        source = SCRIPT.read_text()
        match = re.search(
            r"^forge_create_with_verifier_recovery\(\) \{.*?^\}",
            source,
            re.M | re.S,
        )
        self.assertIsNotNone(match)
        script = match.group() + r'''
set -euo pipefail
scenario=$1
ETH_RPC_URL="https://example.invalid"
VERIFIER_URL="https://example.invalid/verify"
FEE_TOKEN="0x20c0000000000000000000000000000000000000"
trace=$(mktemp)
trap 'rm -f "$trace"' EXIT
sleep() { :; }
cast() {
  case "$1" in
    chain-id) echo 42431 ;;
    abi-encode) echo 0x00000000000000000000000020c0000000000000000000000000000000000000 ;;
    *) return 9 ;;
  esac
}
forge() {
  printf '%s\n' "$1" >> "$trace"
  if [[ "$1" == create ]]; then
    if [[ "$scenario" == success ]]; then
      echo "Deployed to: 0x0123456789abcdef0123456789abcdef01234567"
      return 0
    elif [[ "$scenario" == missing_address ]]; then
      echo "There is no Container instance available at this time"
      return 1
    elif [[ "$scenario" == permanent_error ]]; then
      echo "Error: invalid Solidity source"
      return 1
    fi
    echo "Deployed to: 0x0123456789abcdef0123456789abcdef01234567"
    echo "There is no Container instance available at this time"
    return 1
  fi
  if [[ "$1" == verify-contract ]]; then
    [[ "$scenario" != recovery_failed ]]
    return
  fi
  return 99
}
if forge_create_with_verifier_recovery --broadcast --verify; then
  echo "status=success"
else
  echo "status=failure"
fi
echo "calls=$(tr '\n' ',' < "$trace")"
'''
        return subprocess.run(
            ["bash", "-c", script, "bash", scenario],
            text=True,
            capture_output=True,
            timeout=5,
            check=False,
        )

    def test_successful_create_does_not_verify_again(self):
        result = self.run_recovery("success")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("status=success", result.stdout)
        self.assertIn("calls=create,", result.stdout)

    def test_transient_verifier_failure_retries_without_redeploying(self):
        result = self.run_recovery("recover")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("status=success", result.stdout)
        self.assertIn("calls=create,verify-contract,", result.stdout)

    def test_permanent_verification_error_is_not_retried(self):
        result = self.run_recovery("permanent_error")
        self.assertIn("status=failure", result.stdout)
        self.assertIn("calls=create,", result.stdout)
        self.assertNotIn("verify-contract,", result.stdout)

    def test_without_deployed_address_does_not_retry(self):
        result = self.run_recovery("missing_address")
        self.assertIn("status=failure", result.stdout)
        self.assertNotIn("verify-contract,", result.stdout)

    def test_retry_exhaustion_never_redeploys(self):
        result = self.run_recovery("recovery_failed")
        self.assertIn("status=failure", result.stdout)
        self.assertIn("calls=create,verify-contract,verify-contract,verify-contract,", result.stdout)


if __name__ == "__main__":
    unittest.main()

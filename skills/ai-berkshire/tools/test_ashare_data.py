import subprocess
import sys
import unittest
from unittest import mock

import ashare_data


class AShareDataTests(unittest.TestCase):
    @staticmethod
    def _quote_raw(timestamp='20260731150000'):
        fields = [''] * 50
        fields[1] = '海澜之家'
        fields[2] = '600398'
        fields[3] = '6.30'
        fields[4] = '6.20'
        fields[5] = '6.22'
        fields[6] = '12345'
        fields[30] = timestamp
        fields[31] = '0.10'
        fields[32] = '1.61'
        fields[33] = '6.35'
        fields[34] = '6.18'
        fields[37] = '123456'
        fields[38] = '1.23'
        fields[39] = '14.00'
        fields[44] = '280.00'
        fields[45] = '302.60'
        fields[46] = '1.65'
        return 'v_sh600398="' + '~'.join(fields) + '";'

    def test_quote_preserves_provider_timestamp(self):
        quote = ashare_data._parse_qq_quote(self._quote_raw())

        self.assertEqual(quote['quote_time'], '2026-07-31 15:00:00 Asia/Shanghai')
        self.assertEqual(quote['quote_time_raw'], '20260731150000')
        self.assertEqual(quote['price'], '6.30')

    def test_explicit_beijing_market_is_preserved_for_all_providers(self):
        for code in ('830000', '920001'):
            symbol = code + '.BJ'
            self.assertEqual(ashare_data._qq_code(symbol), 'bj' + code)
            self.assertEqual(ashare_data._em_secid(symbol), '0.' + code)
            with mock.patch.object(ashare_data, '_curl', return_value=''), \
                    mock.patch.object(ashare_data, '_curl_json', return_value={}) as get, \
                    mock.patch('builtins.print'):
                ashare_data.cmd_financials(symbol)
                self.assertIn(symbol, get.call_args.args[1]['filter'])

    def test_implied_shares_do_not_verify_market_cap(self):
        quote = self._quote_raw().replace('302.60', '30260000')
        with mock.patch.object(ashare_data, '_curl', return_value=quote), \
                mock.patch.object(ashare_data, '_fetch_52w', return_value=('-', '-')), \
                mock.patch('builtins.print') as output:
            ashare_data.cmd_valuation('600398')
        self.assertIn('推算总股本', str(output.call_args_list))
        self.assertNotIn('一致', str(output.call_args_list))

    def test_quote_rejects_missing_or_malformed_provider_timestamp(self):
        self.assertEqual(ashare_data._parse_qq_quote(self._quote_raw('')), {})
        self.assertEqual(ashare_data._parse_qq_quote(self._quote_raw('2026-07-31')), {})
        self.assertEqual(ashare_data._parse_qq_quote(self._quote_raw('20261340159999')), {})

    def test_cli_help_is_utf8(self):
        completed = subprocess.run(
            [sys.executable, ashare_data.__file__, '--help'],
            capture_output=True,
            text=True,
            encoding='utf-8',
            check=False,
        )

        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn('A股数据工具', completed.stdout)


if __name__ == '__main__':
    unittest.main()

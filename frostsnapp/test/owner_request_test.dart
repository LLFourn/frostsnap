import 'package:flutter_test/flutter_test.dart';

import '../test_driver/owner_request.dart';

// The reset request wipes the app, so the owner must take it only from a line that IS the
// request — as the app printed it, under whichever prefix the tooling put in front.
void main() {
  test('the request is recognised under each tool prefix', () {
    expect(isSimResetRequest(kSimResetRequestLine), isTrue);
    expect(isSimResetRequest('flutter: $kSimResetRequestLine'), isTrue);
    expect(
      isSimResetRequest('I/flutter ( 3669): $kSimResetRequestLine'),
      isTrue,
    );
    expect(
      isSimResetRequest('I/flutter (12345): $kSimResetRequestLine\r'),
      isTrue,
    );
  });

  test('a line that only mentions the request is not one', () {
    expect(
      isSimResetRequest('saw "$kSimResetRequestLine" in the log'),
      isFalse,
    );
    expect(isSimResetRequest('$kSimResetRequestLine and more'), isFalse);
    expect(isSimResetRequest('flutter: [app] $kSimResetRequestLine'), isFalse);
    expect(isSimResetRequest('[sim-beat]'), isFalse);
    expect(isSimResetRequest(''), isFalse);
  });
}

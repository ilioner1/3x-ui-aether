package sub

import (
	"strings"
	"testing"
	"time"

	"github.com/mhsanaei/3x-ui/v3/internal/database/model"
	"github.com/mhsanaei/3x-ui/v3/internal/web/service"
	"github.com/mhsanaei/3x-ui/v3/internal/xray"
)

func TestCompactSubscription(t *testing.T) {
	inbound := &model.Inbound{Remark: strings.Repeat("آ", 80), Port: 443, Protocol: model.VLESS}
	traffic := xray.ClientTraffic{
		Total: 10 << 30, Up: 1 << 30, Down: 1 << 30,
		ExpiryTime: time.Now().Add(9*24*time.Hour + time.Minute).UnixMilli(),
	}
	email := "reseller-example"
	s := SubService{subscriptionBody: true, adminClients: map[string]bool{email: true}}
	if got := s.genRemark(inbound, email, "", ""); len([]rune(got)) != 26 || strings.Contains(got, email) {
		t.Fatalf("compact display name = %q", got)
	}
	if got := s.subscriptionStatusNames([]string{email}, traffic); len(got) != 2 ||
		!strings.Contains(got[0], "8.00GB") || !strings.Contains(got[1], "9 روز") {
		t.Fatalf("status entries = %v", got)
	}
	s.subscriptionBody = false
	if got := s.subscriptionStatusNames([]string{email}, traffic); len(got) != 0 {
		t.Fatalf("preview received status entries: %v", got)
	}
	s.subscriptionBody = true
	s.remarkTemplate = service.DefaultRemarkTemplate
	if got := s.subscriptionStatusNames([]string{"master-example"}, traffic); len(got) != 0 {
		t.Fatalf("non-admin subscription received admin status entries: %v", got)
	}
	if got := s.genRemark(inbound, "master-example", "", ""); len([]rune(got)) != 26 {
		t.Fatalf("stock master link name = %q", got)
	}
	if got := s.subscriptionStatusNames([]string{email}, xray.ClientTraffic{}); len(got) != 2 ||
		!strings.Contains(got[0], unlimitedMark) || !strings.Contains(got[1], unlimitedMark) {
		t.Fatalf("unlimited subscription status entries = %v", got)
	}
}

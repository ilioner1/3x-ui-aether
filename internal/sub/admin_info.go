package sub

import (
	"strconv"
	"strings"

	"github.com/mhsanaei/3x-ui/v3/internal/database"
	"github.com/mhsanaei/3x-ui/v3/internal/database/model"
	"github.com/mhsanaei/3x-ui/v3/internal/web/service"
	"github.com/mhsanaei/3x-ui/v3/internal/xray"
)

// Use an address reserved for documentation. These entries never create
// server-side listeners or contain anyone's client credentials.
const infoPlaceholderAddress = "192.0.2.1"

func (s *SubService) isAdminClient(email string) bool {
	if !strings.HasPrefix(email, "admin-") && !strings.HasPrefix(email, "reseller-") {
		return false
	}
	if owned, ok := s.adminClients[email]; ok {
		return owned
	}
	db := database.GetDB()
	if db == nil {
		return false
	}
	var owner model.DelegatedClient
	err := db.Table("delegated_clients AS owner").
		Select("owner.id").
		Joins("LEFT JOIN clients AS c ON c.id = owner.client_id").
		Where("c.email = ? OR (owner.client_id IS NULL AND owner.initial_email = ?)", email, email).
		Take(&owner).Error
	if s.adminClients == nil {
		s.adminClients = make(map[string]bool)
	}
	s.adminClients[email] = err == nil
	return err == nil
}

func shortenConfigLabel(label string, maxRunes int) string {
	chars := []rune(strings.Join(strings.Fields(label), " "))
	if len(chars) > maxRunes {
		return string(chars[:maxRunes-1]) + "…"
	}
	return string(chars)
}

func compactConfigLabel(inbound *model.Inbound, host string) string {
	label := inbound.Remark
	if strings.TrimSpace(label) == "" {
		label = string(inbound.Protocol) + " " + strconv.Itoa(inbound.Port)
	}
	main := shortenConfigLabel(label, 26)
	if host = shortenConfigLabel(host, 14); host != "" && host != main {
		return main + " · " + host
	}
	return main
}

func (s *SubService) subscriptionStatusNames(emails []string, traffic xray.ClientTraffic) []string {
	if !s.subscriptionBody || len(emails) == 0 {
		return nil
	}
	if s.remarkTemplate != service.DefaultRemarkTemplate {
		for _, email := range emails {
			if !s.isAdminClient(email) {
				return nil
			}
		}
	}
	ctx := remarkContext{stats: traffic}
	timeLeft := daysLeftLabel(traffic.ExpiryTime)
	if timeLeft != unlimitedMark {
		timeLeft += " روز"
	}
	return []string{
		expandRemarkVars("حجم باقی\u200cمانده: {{TRAFFIC_LEFT}}", ctx),
		"زمان باقی\u200cمانده: " + timeLeft,
	}
}

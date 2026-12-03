package controller

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"net/http"
	"sync"
	"slices"
	"time"

	"github.com/gin-gonic/gin"
	"github.com/google/uuid"
	"golang.org/x/crypto/bcrypt"
	"gorm.io/gorm"
	"gorm.io/gorm/clause"

	"github.com/mhsanaei/3x-ui/v3/internal/database"
	"github.com/mhsanaei/3x-ui/v3/internal/database/model"
	"github.com/mhsanaei/3x-ui/v3/internal/delegation"
	"github.com/mhsanaei/3x-ui/v3/internal/web/service"
)

const (
	salesTrialGroup = "Bot trial inbounds"
	salesTrialAdmin = "bot-trials"
	salesTrialQuota = int64(150 << 20)
	salesTrialPool = 100 * delegateGiB
)

var (
	salesTrialMu sync.Mutex
	errTrialUnavailable = errors.New("no usable inbounds or trial quota remaining")
)

func (a *delegatedController) createSalesTrial(c *gin.Context) {
	var request struct { Reference string `json:"reference"` }
	if err := c.ShouldBindJSON(&request); err != nil || !salesOrderReference.MatchString(request.Reference) {
		pureJsonMsg(c, http.StatusBadRequest, false, "Invalid trial reference.")
		return
	}
	uri, err := (&service.SettingService{}).StandardSubscriptionURI(c.Request.Host)
	if err != nil || uri == "" {
		pureJsonMsg(c, http.StatusConflict, false, "Enable the standard subscription service first.")
		return
	}
	subID, err := a.provisionSalesTrial(request.Reference)
	switch {
	case errors.Is(err, errTrialUnavailable):
		pureJsonMsg(c, http.StatusConflict, false, err.Error())
	case err != nil:
		pureJsonMsg(c, http.StatusInternalServerError, false, "Could not provision trial client.")
	default:
		jsonObj(c, gin.H{"subscriptionUrl": uri + subID}, nil)
	}
}

// A stable ledger entry lets retries resume partial fan-out without issuing another trial.
func (a *delegatedController) provisionSalesTrial(reference string) (string, error) {
	salesTrialMu.Lock()
	defer salesTrialMu.Unlock()
	db := database.GetDB()
	digest := sha256.Sum256([]byte("sales-trial:" + reference))
	email := "trial-" + hex.EncodeToString(digest[:16])
	var admin model.DelegatedAdmin
	var owner model.DelegatedClient
	var ids []int
	err := db.Transaction(func(tx *gorm.DB) error {
		if err := delegation.EligibleInbounds(tx).Where("inbounds.enable = ?", true).Order("inbounds.id").Pluck("inbounds.id", &ids).Error; err != nil {
			return err
		}
		if len(ids) == 0 { return errTrialUnavailable }
		group := model.DelegatedGroup{Name: salesTrialGroup}
		if err := tx.Where("name = ?", salesTrialGroup).FirstOrCreate(&group).Error; err != nil { return err }
		err := tx.Where("username = ?", salesTrialAdmin).Take(&admin).Error
		if errors.Is(err, gorm.ErrRecordNotFound) {
			hash, err := bcrypt.GenerateFromPassword([]byte(uuid.NewString()), bcrypt.DefaultCost)
			if err != nil { return err }
			admin = model.DelegatedAdmin{Username:salesTrialAdmin, PasswordHash:string(hash), GroupID:group.ID, Enabled:true, QuotaBytes:salesTrialPool}
			if err := tx.Create(&admin).Error; err != nil { return err }
		} else if err != nil { return err }
		if admin.GroupID != group.ID { return errTrialUnavailable }
		err = tx.Where("initial_email = ? AND admin_id = ?", email, admin.ID).Take(&owner).Error
		if err == nil && owner.ClientID != nil { return nil }
		if err != nil && !errors.Is(err, gorm.ErrRecordNotFound) { return err }
		if !admin.Enabled || admin.UsedBytes >= admin.QuotaBytes { return errTrialUnavailable }
		if owner.ID == 0 {
			var used int64
			if err := tx.Model(&model.ClientRecord{}).Where("email = ?", email).Count(&used).Error; err != nil { return err }
			if used != 0 { return errTrialUnavailable }
			owner = model.DelegatedClient{AdminID:admin.ID, InitialEmail:email, Label:"Bot trial"}
			if err := tx.Create(&owner).Error; err != nil { return err }
		}
		grants := make([]model.DelegatedInboundGrant, 0, len(ids))
		for _, id := range ids { grants = append(grants, model.DelegatedInboundGrant{GroupID:group.ID, InboundID:id}) }
		return tx.Clauses(clause.OnConflict{DoNothing:true}).CreateInBatches(&grants, 100).Error
	})
	if err != nil { return "", err }
	var record model.ClientRecord
	if owner.ClientID != nil {
		err := db.Select("sub_id").Where("id = ? AND email = ?", *owner.ClientID, email).Take(&record).Error
		return record.SubID, err
	}
	expiry := time.Now().Add(24*time.Hour).UnixMilli()
	subID := uuid.NewString()
	if err := db.Where("email = ?", email).Take(&record).Error; err == nil {
		subID, expiry = record.SubID, record.ExpiryTime
		attached, err := a.clients.GetInboundIdsForRecord(record.Id)
		if err != nil { return "", err }
		missing := ids[:0]
		for _, id := range ids {
			if !slices.Contains(attached, id) { missing = append(missing, id) }
		}
		ids = missing
	} else if !errors.Is(err, gorm.ErrRecordNotFound) { return "", err }
	if len(ids) != 0 {
		payload := service.ClientCreatePayload{Client:model.Client{Email:email, Comment:owner.Label, SubID:subID, Enable:true, TotalGB:salesTrialQuota, ExpiryTime:expiry}, InboundIds:ids}
		restart, err := a.clients.Create(&a.inbounds, &payload)
		if restart { a.xray.SetToNeedRestart() }
		a.xray.SetToNeedReconcile()
		notifyClientsChanged()
		if err != nil { return "", err }
	}
	if err := db.Select("id").Where("email = ?", email).Take(&record).Error; err != nil { return "", err }
	return subID, db.Model(&owner).UpdateColumn("client_id", record.Id).Error
}
